//! End-to-end tests for `sb-mobile-peer-client` (`WO-131`):
//! 1. `wo_131_mobile_bridge_enroll_connect_list_and_notify_e2e`:
//!    Boots a real desktop `CoreRuntime` + `PeerRpcServer`, issues an `sbpair2:` invite, and drives
//!    `init -> preview_invite -> enroll_invite -> list_shared_workspaces -> list_threads ->
//!    subscribe_thread -> poll_events -> disconnect_host` exclusively through
//!    `dispatch_command_json` (the exact same entry point used by Android JNI and C-ABI).
//! 2. `wo_131_notification_tracker_transitions_and_idempotency`:
//!    Verifies `NotificationTracker` state transitions (`Running -> Completed`, `NeedsAttention`,
//!    `InteractionRequested` for approval/question, and `on_remote_pending_interactions`) plus
//!    strict idempotent deduplication.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sb_mobile_peer_client::{
    BridgeCommand, MobileNotificationKind, NotificationTracker, dispatch_command_json,
};
use serde_json::{Value, json};
use workbench_core::command::{CoreEvent, CoreHandle, CoreRuntime, CoreRuntimeConfig, UiCommand};
use workbench_core::model::{
    ApprovalDetail, ApprovalTargetKind, HarnessKind, InteractionCard, InteractionPayload,
    PendingInteractionKind, PendingInteractionRef, QuestionDetail, SequencedTranscriptItem,
    ThinkingLevel, ThreadRunState, TranscriptItem, TurnMetrics,
};
use workbench_core::peer::{
    PeerCapabilities, PeerGrantDraft, RemotePendingInteraction, RemoteThreadViewUpdate,
    decode_pairing_v2_code, encode_pairing_v2_code,
};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_test_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "sb-wo131-{tag}-{}-{seq}-{nanos}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

fn recv_matching<F, T>(handle: &CoreHandle, timeout: Duration, mut pred: F) -> T
where
    F: FnMut(CoreEvent) -> Option<T>,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if let Some(seq) = handle
            .receiver()
            .recv_timeout(remaining.min(Duration::from_millis(80)))
            && let Some(found) = pred(seq.event)
        {
            return found;
        }
    }
    panic!("timed out waiting for expected CoreEvent after {timeout:?}");
}

fn spawn_desktop_node(dir: &Path) -> (CoreHandle, String, SocketAddr) {
    let node_dir = dir.join("desktop");
    std::fs::create_dir_all(&node_dir).expect("create desktop node dir");
    let db_path = node_dir.join("desktop.sqlite");
    let cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_peer_identity_dir(Some(node_dir.join("peer_identity")))
        .with_peer_listen_addr(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            true,
        );
    let handle = CoreRuntime::spawn_file(db_path, cfg);
    let (host_id, listen_addr) = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } => Some((host_id, listen_addr.parse::<SocketAddr>().unwrap())),
        _ => None,
    });
    (handle, host_id, listen_addr)
}

fn invoke(cmd: Value) -> (String, Value) {
    let raw = dispatch_command_json(&cmd.to_string());
    let parsed: Value = serde_json::from_str(&raw).expect("bridge must return valid JSON");
    (raw, parsed)
}

#[test]
fn wo_131_mobile_bridge_enroll_connect_list_and_notify_e2e() {
    let dir = temp_test_dir("e2e");
    let (server, server_id, server_addr) = spawn_desktop_node(&dir);

    // 1. Open and share a desktop workspace + create a thread inside it.
    let ws_dir = dir.join("shared-ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    server
        .try_send(UiCommand::OpenWorkspace {
            path: ws_dir.to_string_lossy().into_owned(),
        })
        .unwrap();
    let project = recv_matching(&server, Duration::from_secs(5), |ev| match ev {
        CoreEvent::WorkspaceOpened { project, .. } => Some(project),
        _ => None,
    });

    server
        .try_send(UiCommand::SetSharedWorkspaceEnabled {
            project_id: project.id.clone(),
            shared_workspace_id: Some("sws-mobile-e2e".into()),
            enabled: true,
        })
        .unwrap();
    recv_matching(&server, Duration::from_secs(5), |ev| match ev {
        CoreEvent::SharedWorkspaceUpdated { workspace, .. }
            if workspace.shared_workspace_id == "sws-mobile-e2e" && workspace.enabled =>
        {
            Some(())
        }
        _ => None,
    });

    server
        .try_send(UiCommand::CreateThread {
            workspace_id: project.id.clone(),
            title: "Mobile E2E Thread".into(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-5.4".into()),
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    let thread_id = recv_matching(&server, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadCreated { thread, .. } if thread.title == "Mobile E2E Thread" => {
            Some(thread.id)
        }
        _ => None,
    });

    // 2. Issue an `sbpair2:` invite code on the desktop host and point its endpoint to loopback.
    let mut allowed_models = BTreeMap::new();
    allowed_models.insert(HarnessKind::Codex, vec!["gpt-5.4".into()]);
    let draft = PeerGrantDraft {
        allowed_workspace_ids: vec!["sws-mobile-e2e".into()],
        allowed_harnesses: vec![HarnessKind::Codex],
        allowed_models,
        capabilities: PeerCapabilities::read_only(),
        expires_at_ms: None,
    };
    server
        .try_send(UiCommand::GeneratePermissionedPairingCode {
            draft,
            ttl_ms: Some(120_000),
        })
        .unwrap();
    let issued_code = recv_matching(&server, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PermissionedPairingCodeGenerated { code, .. } => Some(code),
        _ => None,
    });
    let mut decoded_invite = decode_pairing_v2_code(&issued_code).expect("decode sbpair2");
    let invite_secret = decoded_invite.secret.clone();
    decoded_invite.endpoints = vec![server_addr.to_string()];
    let dialable_code = encode_pairing_v2_code(&decoded_invite).expect("re-encode sbpair2");

    // 3. Drive mobile client strictly through `dispatch_command_json` (JNI/C-ABI unified entry).
    let mobile_dir = dir.join("mobile-files");
    let (init_raw, init_resp) = invoke(json!({
        "cmd": "init",
        "data_dir": mobile_dir.to_string_lossy(),
    }));
    assert_eq!(init_resp["ok"], json!(true), "init failed: {init_raw}");
    let mobile_host_id = init_resp["data"]["mobile_host_id"]
        .as_str()
        .expect("mobile_host_id");
    let mobile_cert_fp = init_resp["data"]["mobile_cert_fp"]
        .as_str()
        .expect("mobile_cert_fp");
    assert!(mobile_host_id.starts_with("wb-"));
    assert_eq!(mobile_cert_fp.len(), 64);
    assert!(
        !init_raw.contains("BEGIN PRIVATE KEY"),
        "init response must never leak private key material"
    );

    let (preview_raw, preview_resp) = invoke(json!({
        "cmd": "preview_invite",
        "code": dialable_code,
    }));
    assert_eq!(
        preview_resp["ok"],
        json!(true),
        "preview_invite failed: {preview_raw}"
    );
    assert_eq!(preview_resp["data"]["issuer_host_id"], json!(server_id));
    assert_eq!(preview_resp["data"]["workspace_count"], json!(1));
    assert_eq!(preview_resp["data"]["harness_count"], json!(1));
    assert_eq!(preview_resp["data"]["model_count"], json!(1));
    assert_eq!(preview_resp["data"]["has_direct_endpoints"], json!(true));
    assert!(
        !preview_raw.contains(&invite_secret),
        "preview_invite must never leak sbpair2 secret"
    );

    let (enroll_raw, enroll_resp) = invoke(json!({
        "cmd": "enroll_invite",
        "code": dialable_code,
        "device_name": "Pixel 9 Pro",
    }));
    assert_eq!(
        enroll_resp["ok"],
        json!(true),
        "enroll_invite failed: {enroll_raw}"
    );
    assert_eq!(enroll_resp["data"]["host_id"], json!(server_id));
    assert_eq!(enroll_resp["data"]["grant_version"], json!(1));
    assert!(
        !enroll_raw.contains(&invite_secret) && !enroll_raw.contains("BEGIN PRIVATE KEY"),
        "enroll_invite response must never leak secret or private key"
    );

    let (status_raw, status_resp) = invoke(json!({
        "cmd": "host_connection_status",
        "host_id": server_id,
    }));
    assert_eq!(
        status_resp["ok"],
        json!(true),
        "host_connection_status failed: {status_raw}"
    );
    assert_eq!(status_resp["data"]["connected"], json!(true));

    let (ws_raw, ws_resp) = invoke(json!({
        "cmd": "list_shared_workspaces",
        "host_id": server_id,
    }));
    assert_eq!(
        ws_resp["ok"],
        json!(true),
        "list_shared_workspaces failed: {ws_raw}"
    );
    let workspaces = ws_resp["data"]["workspaces"]
        .as_array()
        .expect("workspaces array");
    assert_eq!(workspaces.len(), 1);
    assert_eq!(
        workspaces[0]["shared_workspace_id"],
        json!("sws-mobile-e2e")
    );

    let (threads_raw, threads_resp) = invoke(json!({
        "cmd": "list_threads",
        "host_id": server_id,
        "shared_workspace_id": "sws-mobile-e2e",
    }));
    assert_eq!(
        threads_resp["ok"],
        json!(true),
        "list_threads failed: {threads_raw}"
    );
    let threads = threads_resp["data"]["threads"]
        .as_array()
        .expect("threads array");
    assert_eq!(threads.len(), 1);
    assert_eq!(threads[0]["thread_id"], json!(thread_id));
    assert_eq!(threads[0]["title"], json!("Mobile E2E Thread"));

    let (sub_raw, sub_resp) = invoke(json!({
        "cmd": "subscribe_thread",
        "host_id": server_id,
        "thread_id": thread_id,
        "shared_workspace_id": "sws-mobile-e2e",
    }));
    assert_eq!(
        sub_resp["ok"],
        json!(true),
        "subscribe_thread failed: {sub_raw}"
    );
    let subscription_id = sub_resp["data"]["subscription_id"]
        .as_u64()
        .expect("subscription_id");

    // Append a transcript item on desktop and verify it streams into `poll_events`.
    server
        .try_send(UiCommand::AppendTranscriptItem {
            thread_id: thread_id.clone(),
            item: Box::new(TranscriptItem::assistant(
                "msg-mobile-1",
                "hello from desktop",
                "刚刚",
                false,
            )),
        })
        .unwrap();
    recv_matching(&server, Duration::from_secs(5), |ev| match ev {
        CoreEvent::TranscriptItemAppended {
            thread_id: tid, ..
        } if tid == thread_id => Some(()),
        _ => None,
    });

    let mut saw_connected = false;
    let mut saw_stream_event = false;
    let poll_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < poll_deadline && (!saw_connected || !saw_stream_event) {
        let (_, poll_resp) = invoke(json!({
            "cmd": "poll_events",
            "timeout_ms": 200,
        }));
        assert_eq!(poll_resp["ok"], json!(true));
        if let Some(events) = poll_resp["data"]["events"].as_array() {
            for ev in events {
                match ev["type"].as_str() {
                    Some("host_state_changed")
                        if ev["host_id"] == json!(server_id)
                            && ev["connected"] == json!(true) =>
                    {
                        saw_connected = true;
                    }
                    Some("thread_stream_event")
                        if ev["host_id"] == json!(server_id)
                            && ev["subscription_id"] == json!(subscription_id)
                            && ev["thread_id"] == json!(thread_id) =>
                    {
                        saw_stream_event = true;
                    }
                    _ => {}
                }
            }
        }
    }
    assert!(saw_connected, "expected HostStateChanged(connected=true)");
    assert!(saw_stream_event, "expected ThreadStreamEvent from live push");

    let (_, unsub_resp) = invoke(json!({
        "cmd": "unsubscribe_thread",
        "host_id": server_id,
        "subscription_id": subscription_id,
    }));
    assert_eq!(unsub_resp["ok"], json!(true));

    let (_, disc_resp) = invoke(json!({
        "cmd": "disconnect_host",
        "host_id": server_id,
    }));
    assert_eq!(disc_resp["ok"], json!(true));
    assert_eq!(disc_resp["data"]["connected"], json!(false));

    server.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo_131_notification_tracker_transitions_and_idempotency() {
    let mut tracker = NotificationTracker::new();
    let host_id = "wb-desktop001";
    let host_name = "Workstation";
    let thread_id = "thr-1";
    let title = "Fix build pipeline";

    // 1. Seed initial Idle state -> produces no notification.
    let seeded = tracker.seed_thread_state(
        host_id,
        host_name,
        thread_id,
        title,
        &ThreadRunState::Idle,
        &[],
        1_000,
    );
    assert!(seeded.is_empty());

    // 2. Idle -> Running -> Completed triggers exactly one TaskCompleted notification.
    let running_ev = tracker.on_thread_view_update(
        host_id,
        host_name,
        thread_id,
        title,
        &RemoteThreadViewUpdate::ThreadStateUpdated {
            state: ThreadRunState::Running {
                action_summary: "Running tests".into(),
            },
            turn_metrics: TurnMetrics::default(),
        },
        1_100,
    );
    assert!(running_ev.is_empty());

    let completed_ev = tracker.on_thread_view_update(
        host_id,
        host_name,
        thread_id,
        title,
        &RemoteThreadViewUpdate::ThreadStateUpdated {
            state: ThreadRunState::Completed,
            turn_metrics: TurnMetrics::default(),
        },
        1_200,
    );
    assert_eq!(completed_ev.len(), 1);
    assert_eq!(completed_ev[0].kind, MobileNotificationKind::TaskCompleted);
    assert_eq!(completed_ev[0].host_id, host_id);
    assert_eq!(completed_ev[0].host_name, host_name);
    assert_eq!(completed_ev[0].thread_id, thread_id);
    assert_eq!(completed_ev[0].thread_title, title);

    // Replaying Completed without a new Running epoch MUST be deduplicated.
    let dup_completed = tracker.on_thread_view_update(
        host_id,
        host_name,
        thread_id,
        title,
        &RemoteThreadViewUpdate::ThreadStateUpdated {
            state: ThreadRunState::Completed,
            turn_metrics: TurnMetrics::default(),
        },
        1_250,
    );
    assert!(dup_completed.is_empty());

    // 3. Order B: NeedsAttention arrives BEFORE InteractionRequested in the same approval turn
    //    -> emits exactly 1 ApprovalRequired notification total (mutually exclusive).
    let needs_attn = tracker.on_thread_view_update(
        host_id,
        host_name,
        thread_id,
        title,
        &RemoteThreadViewUpdate::ThreadStateUpdated {
            state: ThreadRunState::NeedsAttention,
            turn_metrics: TurnMetrics::default(),
        },
        1_300,
    );
    assert_eq!(needs_attn.len(), 1);
    assert_eq!(needs_attn[0].kind, MobileNotificationKind::ApprovalRequired);

    let dup_needs_attn = tracker.on_thread_view_update(
        host_id,
        host_name,
        thread_id,
        title,
        &RemoteThreadViewUpdate::ThreadStateUpdated {
            state: ThreadRunState::NeedsAttention,
            turn_metrics: TurnMetrics::default(),
        },
        1_350,
    );
    assert!(dup_needs_attn.is_empty());

    let approval_card_order_b = InteractionCard {
        id: "int-approve-order-b".into(),
        related_tool_id: None,
        title: "Run cargo release".into(),
        summary: "Execute shell command".into(),
        payload: InteractionPayload::Approval(ApprovalDetail {
            target: ApprovalTargetKind::Command,
            command: Some("cargo build --release".into()),
            cwd: None,
            diff_files: Vec::new(),
            reason: None,
        }),
        resolution: None,
    };
    let approval_after_needs_attn = tracker.on_thread_view_update(
        host_id,
        host_name,
        thread_id,
        title,
        &RemoteThreadViewUpdate::InteractionRequested {
            item: Box::new(SequencedTranscriptItem {
                item_seq: 9,
                item: TranscriptItem::interaction("item-approve-b", approval_card_order_b),
            }),
            state: ThreadRunState::NeedsAttention,
            pending_interactions: vec![PendingInteractionRef {
                id: "int-approve-order-b".into(),
                kind: PendingInteractionKind::Approval,
                summary: "Approve command execution".into(),
            }],
        },
        1_360,
    );
    assert!(
        approval_after_needs_attn.is_empty(),
        "same approval turn must not emit a second ApprovalRequired after NeedsAttention fallback"
    );

    // 4. Order A (fresh Running turn): InteractionRequested arrives BEFORE
    //    ThreadStateUpdated{NeedsAttention} -> emits exactly 1 ApprovalRequired total.
    assert!(
        tracker
            .on_thread_view_update(
                host_id,
                host_name,
                thread_id,
                title,
                &RemoteThreadViewUpdate::ThreadStateUpdated {
                    state: ThreadRunState::Running {
                        action_summary: "Preparing next tool call".into(),
                    },
                    turn_metrics: TurnMetrics::default(),
                },
                1_380,
            )
            .is_empty()
    );

    let approval_card = InteractionCard {
        id: "int-approve-1".into(),
        related_tool_id: None,
        title: "Run cargo release".into(),
        summary: "Execute shell command".into(),
        payload: InteractionPayload::Approval(ApprovalDetail {
            target: ApprovalTargetKind::Command,
            command: Some("cargo build --release".into()),
            cwd: None,
            diff_files: Vec::new(),
            reason: None,
        }),
        resolution: None,
    };
    let approval_update = RemoteThreadViewUpdate::InteractionRequested {
        item: Box::new(SequencedTranscriptItem {
            item_seq: 10,
            item: TranscriptItem::interaction("item-approve-1", approval_card),
        }),
        state: ThreadRunState::NeedsAttention,
        pending_interactions: vec![PendingInteractionRef {
            id: "int-approve-1".into(),
            kind: PendingInteractionKind::Approval,
            summary: "Approve command execution".into(),
        }],
    };
    let approval_notifs = tracker.on_thread_view_update(
        host_id,
        host_name,
        thread_id,
        title,
        &approval_update,
        1_400,
    );
    assert_eq!(approval_notifs.len(), 1);
    assert_eq!(
        approval_notifs[0].kind,
        MobileNotificationKind::ApprovalRequired
    );
    assert_eq!(approval_notifs[0].summary, "Approve command execution");

    // Trailing ThreadStateUpdated{NeedsAttention} for the same approval turn MUST be suppressed.
    let trailing_needs_attn = tracker.on_thread_view_update(
        host_id,
        host_name,
        thread_id,
        title,
        &RemoteThreadViewUpdate::ThreadStateUpdated {
            state: ThreadRunState::NeedsAttention,
            turn_metrics: TurnMetrics::default(),
        },
        1_410,
    );
    assert!(
        trailing_needs_attn.is_empty(),
        "NeedsAttention after InteractionRequested must not emit a duplicate ApprovalRequired"
    );

    // Duplicate InteractionRequested with same interaction_id is suppressed.
    let dup_approval = tracker.on_thread_view_update(
        host_id,
        host_name,
        thread_id,
        title,
        &approval_update,
        1_450,
    );
    assert!(dup_approval.is_empty());

    // 5. InteractionRequested (Question) triggers QuestionRequired once per interaction_id.
    let question_card = InteractionCard {
        id: "int-question-1".into(),
        related_tool_id: None,
        title: "Choose deployment target".into(),
        summary: "Staging or Production?".into(),
        payload: InteractionPayload::Question(QuestionDetail {
            prompt: "Staging or Production?".into(),
            multi_select: false,
            options: Vec::new(),
            allow_free_text: true,
            multiline: false,
            free_text_placeholder: None,
            draft_selected: Vec::new(),
            draft_free_text: String::new(),
            prompts: Vec::new(),
        }),
        resolution: None,
    };
    let question_update = RemoteThreadViewUpdate::InteractionRequested {
        item: Box::new(SequencedTranscriptItem {
            item_seq: 11,
            item: TranscriptItem::interaction("item-question-1", question_card),
        }),
        state: ThreadRunState::NeedsAttention,
        pending_interactions: Vec::new(),
    };
    let question_notifs = tracker.on_thread_view_update(
        host_id,
        host_name,
        thread_id,
        title,
        &question_update,
        1_500,
    );
    assert_eq!(question_notifs.len(), 1);
    assert_eq!(
        question_notifs[0].kind,
        MobileNotificationKind::QuestionRequired
    );
    assert_eq!(question_notifs[0].summary, "Staging or Production?");

    // Duplicate via `on_remote_pending_interactions` with same interaction_id is also suppressed.
    let dup_via_list = tracker.on_remote_pending_interactions(
        host_id,
        host_name,
        &[RemotePendingInteraction {
            host_id: host_id.into(),
            shared_workspace_id: "sws-1".into(),
            thread_id: thread_id.into(),
            thread_title: title.into(),
            harness: HarnessKind::Codex,
            interaction_id: "int-question-1".into(),
            kind: PendingInteractionKind::Question,
            summary: "Staging or Production?".into(),
            updated_at_ms: 1_550,
        }],
        1_550,
    );
    assert!(dup_via_list.is_empty());

    // A brand-new run epoch (`Running -> Completed`) emits a fresh `TaskCompleted`.
    assert!(
        tracker
            .on_thread_view_update(
                host_id,
                host_name,
                thread_id,
                title,
                &RemoteThreadViewUpdate::ThreadStateUpdated {
                    state: ThreadRunState::Running {
                        action_summary: "Second run".into(),
                    },
                    turn_metrics: TurnMetrics::default(),
                },
                1_600,
            )
            .is_empty()
    );
    let second_complete = tracker.on_thread_view_update(
        host_id,
        host_name,
        thread_id,
        title,
        &RemoteThreadViewUpdate::ThreadStateUpdated {
            state: ThreadRunState::Completed,
            turn_metrics: TurnMetrics::default(),
        },
        1_700,
    );
    assert_eq!(second_complete.len(), 1);
    assert_eq!(
        second_complete[0].kind,
        MobileNotificationKind::TaskCompleted
    );
}

#[test]
fn wo_131_bridge_command_case_insensitive_harness_and_thinking_level() {
    let lower_cmd: BridgeCommand = serde_json::from_value(json!({
        "cmd": "create_thread",
        "host_id": "wb-1",
        "shared_workspace_id": "sws-1",
        "harness": "codex",
        "first_prompt": "hello",
        "thinking_level": "xhigh",
    }))
    .expect("lowercase harness and thinking_level must parse");
    assert!(matches!(
        lower_cmd,
        BridgeCommand::CreateThread {
            harness: HarnessKind::Codex,
            thinking_level: Some(ThinkingLevel::XHigh),
            ..
        }
    ));

    let pascal_cmd: BridgeCommand = serde_json::from_value(json!({
        "cmd": "create_thread",
        "host_id": "wb-1",
        "shared_workspace_id": "sws-1",
        "harness": "Agy",
        "first_prompt": "hello",
        "thinking_level": "High",
    }))
    .expect("PascalCase harness and thinking_level must parse");
    assert!(matches!(
        pascal_cmd,
        BridgeCommand::CreateThread {
            harness: HarnessKind::Agy,
            thinking_level: Some(ThinkingLevel::High),
            ..
        }
    ));

    let update_cmd: BridgeCommand = serde_json::from_value(json!({
        "cmd": "update_thread_config",
        "host_id": "wb-1",
        "thread_id": "thr-1",
        "thinking_level": "medium",
    }))
    .expect("lowercase thinking_level in update_thread_config must parse");
    assert!(matches!(
        update_cmd,
        BridgeCommand::UpdateThreadConfig {
            thinking_level: Some(ThinkingLevel::Medium),
            ..
        }
    ));
}
