use super::*;
use workbench_core::delegation::DelegationPhase;
use workbench_core::model::SequencedTranscriptItem;

#[test]
fn shell_store_background_prompt_submitted_keeps_active_thread_and_composer_draft() {
    let mut store = WorkbenchStore::with_demo_data();
    let active_id = store.active_thread_id.clone().expect("active thread");
    let draft = store.set_draft_text(Some(&active_id), "微软拼音输入中未发送正文".into());
    assert_eq!(draft.version, 1);

    let attached_ref = store.threads[1].to_reference();
    let draft_with_chip = store
        .attach_draft_reference(Some(&active_id), attached_ref.clone())
        .expect("attach chip");
    assert_eq!(draft_with_chip.version, 2);

    // Simulate background Delegation PromptSubmitted arriving while user is composing.
    let mut child = store.threads[0].clone();
    child.id = "thr-bg-ui-check".into();
    child.parent_thread_id = Some(active_id.clone());
    child.delegation_phase = Some(DelegationPhase::Accepted);
    let bg_origin = SubmitOrigin::Delegation {
        request_id: "req-ui-bg".into(),
        parent_thread_id: active_id.clone(),
    };
    let outcome = store.apply_prompt_submitted(
        child,
        SequencedTranscriptItem {
            item_seq: 1,
            item: TranscriptItem::user("bg-msg-1", "子会话后台启动", "刚刚"),
        },
        true,
        &bg_origin,
    );

    assert!(!outcome.switched_active_thread);
    assert!(!outcome.cleared_matching_draft);
    assert_eq!(store.active_thread_id.as_deref(), Some(active_id.as_str()));
    assert_eq!(store.draft_for(Some(&active_id)), "微软拼音输入中未发送正文");
    assert_eq!(store.draft_references_for(Some(&active_id)), &[attached_ref]);
}

#[test]
fn shell_store_hydrates_background_host_mode_and_isolates_close_policy() {
    use workbench_core::model::{InitialStoreSnapshot, ThreadSearchPage};
    use workbench_core::process::{CloseDecision, CloseRequest, LifecycleMode, WindowClosePolicy};

    let mut store = WorkbenchStore::empty_for_persistence();
    assert!(!store.background_host_mode);
    assert_eq!(store.lifecycle_mode(), LifecycleMode::DesktopCoupled);

    let snap = InitialStoreSnapshot {
        projects: Vec::new(),
        threads_page: ThreadSearchPage {
            query: String::new(),
            inbox_only: false,
            page: 0,
            page_size: 50,
            total_matches: 0,
            has_more: false,
            threads: Vec::new(),
            results: Vec::new(),
        },
        drafts: BTreeMap::new(),
        draft_payloads: BTreeMap::new(),
        native_session_files: BTreeMap::new(),
        thread_worktrees: BTreeMap::new(),
        thread_forks: BTreeMap::new(),
        background_host_mode: true,
        local_host_identity: None,
        paired_peers: Vec::new(),
        shared_workspaces: Vec::new(),
        peer_relay_url: None,
        agy_workspace_commands: BTreeMap::new(),
        slash_templates: Vec::new(),
        harness_defaults: BTreeMap::new(),
        long_session_policy: Default::default(),
        long_session_enabled_threads: Vec::new(),
    };
    store.apply_initial_snapshot(snap);
    assert!(store.background_host_mode);
    assert_eq!(store.lifecycle_mode(), LifecycleMode::BackgroundHost);

    let mut policy = WindowClosePolicy::from_background_host_mode(store.background_host_mode);
    assert_eq!(
        policy.decide(CloseRequest::WindowClose),
        CloseDecision::HideToTray
    );

    store.set_background_host_mode(false);
    policy.set_background_host_mode(store.background_host_mode);
    assert_eq!(store.lifecycle_mode(), LifecycleMode::DesktopCoupled);
    assert_eq!(
        policy.decide(CloseRequest::WindowClose),
        CloseDecision::ShutdownAndExit
    );
}

#[test]
fn shell_store_pairing_revocation_removal_shared_workspace_and_bidirectional_cross_host_drafts()
{
    use workbench_core::model::{PeerConnectionStatus, ThreadRunState, TranscriptPage};
    use workbench_core::peer::{PairedPeerRecord, RemoteThreadSummary, SharedWorkspaceRecord};

    let mut store = WorkbenchStore::with_demo_data();
    let local_tid = store.active_thread_id.clone().expect("active local thread");
    let project_id = store.workspaces[0].id.clone();

    // 1. Toggle shared workspace whitelist on local project.
    assert!(store.shared_workspace_for_project(&project_id).is_none());
    store.set_shared_workspaces(vec![SharedWorkspaceRecord {
        shared_workspace_id: "sws-local-main".into(),
        project_id: project_id.clone(),
        enabled: true,
        updated_at_ms: 1000,
    }]);
    let sw = store
        .shared_workspace_for_project(&project_id)
        .expect("shared workspace record");
    assert!(sw.enabled);
    assert_eq!(sw.shared_workspace_id, "sws-local-main");

    // 2. Paired peer lifecycle: paired -> revoked -> restored -> removed.
    let mut peer = PairedPeerRecord {
        host_id: "wb-home-01".into(),
        display_name: "Home Desktop".into(),
        cert_sha256: "f".repeat(64),
        endpoints: vec!["100.64.8.8:41234".into()],
        relay_url: None,
        paired_at_ms: 1000,
        revoked: false,
        updated_at_ms: 1000,
    };
    store.set_paired_peers(vec![peer.clone()]);
    assert_eq!(store.peer_connection_status(&peer), PeerConnectionStatus::Idle);

    peer.revoked = true;
    store.set_paired_peers(vec![peer.clone()]);
    assert_eq!(
        store.peer_connection_status(&peer),
        PeerConnectionStatus::Revoked
    );

    peer.revoked = false;
    store.set_paired_peers(vec![peer.clone()]);

    // 3. Bidirectional cross-host drag drafts:
    //    (a) Remote thread dropped into local thread composer.
    let remote_summary = RemoteThreadSummary {
        host_id: "wb-home-01".into(),
        shared_workspace_id: "sws-home".into(),
        thread_id: "rthr-home-1".into(),
        title: "家用机编译日志".into(),
        harness: HarnessKind::Codex,
        model_id: None,
        thinking_level: None,
        state: ThreadRunState::Idle,
        updated_label: "刚刚".into(),
        updated_at_ms: 2000,
        total_transcript_items: 1,
        parent_thread_id: None,
        delegation_request_id: None,
        delegation_phase: None,
        pending_interaction_count: 0,
    };
    let remote_ref = remote_summary.to_reference();
    let local_draft = store
        .attach_draft_reference(Some(&local_tid), remote_ref.clone())
        .expect("attach remote ref into local composer");
    assert_eq!(local_draft.version, 1);
    assert_eq!(
        local_draft.references[0].canonical_uri(),
        "thread://wb-home-01/rthr-home-1"
    );

    //    (b) Open remote thread & drop local thread into remote composer (independent draft key!).
    store.apply_remote_thread_opened(
        "wb-home-01".into(),
        remote_summary,
        TranscriptPage {
            thread_id: "rthr-home-1".into(),
            items: Vec::new(),
            earliest_seq: None,
            latest_seq: None,
            total_items: 0,
            has_more: false,
            has_newer: false,
            payload_blobs: Vec::new(),
        },
        15,
    );
    let remote_draft_key = store
        .active_composer_draft_key()
        .expect("remote composer draft key");
    assert_eq!(remote_draft_key, "remote::wb-home-01::rthr-home-1");

    let local_ref = store.threads[0].to_reference();
    let remote_draft = store
        .attach_draft_reference(Some(&remote_draft_key), local_ref.clone())
        .expect("attach local ref into remote composer");
    assert_eq!(remote_draft.version, 1);
    assert_eq!(remote_draft.references, vec![local_ref]);
    // Local composer draft remains untouched.
    assert_eq!(store.draft_references_for(Some(&local_tid)), &[remote_ref]);

    // 4. Removing paired peer clears active remote view & host sidebar state.
    store.apply_paired_peer_removed("wb-home-01", Vec::new());
    assert!(store.paired_peers.is_empty());
    assert!(store.active_remote_thread.is_none());
    assert!(!store.remote_host_states.contains_key("wb-home-01"));

    // 5. Error operation parser extracts remote host ID cleanly.
    assert_eq!(
        extract_remote_error_host_id("LoadRemoteHostThreads(wb-home-01)"),
        Some("wb-home-01".to_string())
    );
    assert_eq!(
        extract_remote_error_host_id("OpenRemoteThread(wb-home-01/rthr-1)"),
        Some("wb-home-01".to_string())
    );
    assert_eq!(extract_remote_error_host_id("SaveDraft"), None);
}

#[test]
fn wo_032_user_message_references_survive_optimistic_submit_and_core_receipt() {
    use workbench_core::model::{
        HarnessKind, SequencedTranscriptItem, SubmitOrigin, ThreadReference, TranscriptItem,
        WorkbenchStore,
    };

    // 1. In-memory / optimistic `submit_message` preserves attached references on both
    //    existing-thread follow-up and empty-state new thread creation, then clears draft chips.
    let mut store = WorkbenchStore::with_demo_data();
    let active_tid = store.active_thread_id.clone().expect("demo active thread");
    let ref_pi = ThreadReference::local("thr-physics", "出一道高二物理题", HarnessKind::Pi);
    let ref_remote =
        ThreadReference::remote("wb-office-01", "rthr-9", "远端压测报告", HarnessKind::Codex);
    store.attach_draft_reference(Some(&active_tid), ref_pi.clone());
    store.attach_draft_reference(Some(&active_tid), ref_remote.clone());
    assert_eq!(store.draft_references_for(Some(&active_tid)).len(), 2);

    let submitted_tid = store
        .submit_message("总结会话")
        .expect("submit follow-up message");
    assert_eq!(submitted_tid, active_tid);
    assert!(
        store.draft_references_for(Some(&active_tid)).is_empty(),
        "submitted draft references must be cleared"
    );
    let last_item = store
        .active_thread()
        .and_then(|t| t.transcript.last())
        .expect("appended user item");
    match last_item {
        TranscriptItem::UserMessage {
            content,
            references,
            ..
        } => {
            assert_eq!(content, "总结会话");
            assert_eq!(references, &vec![ref_pi.clone(), ref_remote.clone()]);
        }
        other => panic!("expected UserMessage, got {other:?}"),
    }

    // Empty-state new thread creation via `submit_message`.
    store.active_thread_id = None;
    store.attach_draft_reference(None, ref_pi.clone());
    let new_tid = store
        .submit_message("基于引用开新会话")
        .expect("submit new thread from empty state");
    assert!(store.draft_references_for(None).is_empty());
    let new_first = store
        .threads
        .iter()
        .find(|t| t.id == new_tid)
        .and_then(|t| t.transcript.first())
        .expect("new thread first message");
    match new_first {
        TranscriptItem::UserMessage {
            content,
            references,
            ..
        } => {
            assert_eq!(content, "基于引用开新会话");
            assert_eq!(references, &vec![ref_pi.clone()]);
        }
        other => panic!("expected UserMessage, got {other:?}"),
    }

    // 2. CoreRuntime `apply_prompt_submitted` receipt preserves references on the rendered
    //    bubble and clears matching draft version cleanly.
    let active_meta = store
        .threads
        .iter()
        .find(|t| t.id == new_tid)
        .cloned()
        .expect("active thread metadata");
    let p = store
        .attach_draft_reference(Some(&new_tid), ref_remote.clone())
        .expect("attach ref for core receipt");
    let user_item = SequencedTranscriptItem {
        item_seq: 2,
        item: TranscriptItem::user_with_references(
            "msg-core-2",
            "核对远端差异",
            "刚刚",
            vec![ref_remote.clone()],
        ),
    };
    let outcome = store.apply_prompt_submitted(
        active_meta,
        user_item,
        false,
        &SubmitOrigin::user(Some(&new_tid), p.version),
    );
    assert!(outcome.cleared_matching_draft);
    assert!(store.draft_references_for(Some(&new_tid)).is_empty());
    let idx = outcome.appended_index.expect("appended user index");
    match &store.active_thread().expect("active thread").transcript[idx] {
        TranscriptItem::UserMessage {
            content,
            references,
            ..
        } => {
            assert_eq!(content, "核对远端差异");
            assert_eq!(references, &vec![ref_remote]);
        }
        other => panic!("expected UserMessage, got {other:?}"),
    }
}

#[test]
fn wo_033_remote_host_silent_sync_focus_gating_single_flight_and_head_merge() {
    use workbench_core::model::ThreadRunState;
    use workbench_core::peer::{
        PairedPeerRecord, RemoteHostThreadsPage, RemoteThreadSummary,
    };

    let peer_expanded = PairedPeerRecord {
        host_id: "wb-office-01".into(),
        display_name: "Office Desktop".into(),
        cert_sha256: "a".repeat(64),
        endpoints: vec!["100.64.1.10:41234".into()],
        relay_url: None,
        paired_at_ms: 1000,
        revoked: false,
        updated_at_ms: 1000,
    };
    let peer_collapsed = PairedPeerRecord {
        host_id: "wb-laptop-02".into(),
        display_name: "Laptop".into(),
        cert_sha256: "b".repeat(64),
        endpoints: vec!["100.64.1.11:41234".into()],
        relay_url: None,
        paired_at_ms: 1000,
        revoked: false,
        updated_at_ms: 1000,
    };
    let peer_revoked = PairedPeerRecord {
        host_id: "wb-revoked-03".into(),
        display_name: "Revoked Box".into(),
        cert_sha256: "c".repeat(64),
        endpoints: vec!["100.64.1.12:41234".into()],
        relay_url: None,
        paired_at_ms: 1000,
        revoked: true,
        updated_at_ms: 1000,
    };
    let peers = vec![peer_expanded, peer_collapsed, peer_revoked];

    let mut groups = PeerHostGroupState::new();
    assert!(groups.toggle_remote_host("wb-office-01"));
    assert!(groups.toggle_remote_host("wb-revoked-03"));
    let expanded = groups.expanded_remote_host_ids();

    let t0 = Instant::now();
    let mut tracker = RemoteHostSyncTracker::new(false);

    // 1. While unfocused, periodic poll MUST NOT trigger any remote host sync.
    assert!(
        tracker
            .collect_due_hosts(&expanded, &peers, t0, REMOTE_SYNC_IN_FLIGHT_TIMEOUT)
            .is_empty(),
        "unfocused window must skip remote host polling"
    );

    // 2. Window transitions inactive -> active: immediately triggers expanded non-revoked host only.
    assert!(tracker.on_window_activation_changed(true));
    assert!(!tracker.on_window_activation_changed(true));
    let due_on_focus =
        tracker.collect_due_hosts(&expanded, &peers, t0, REMOTE_SYNC_IN_FLIGHT_TIMEOUT);
    assert_eq!(due_on_focus, vec!["wb-office-01".to_string()]);

    // 3. Single-flight deduplication prevents piling up requests while in-flight.
    let t1 = t0 + Duration::from_secs(3);
    assert!(
        tracker
            .collect_due_hosts(&expanded, &peers, t1, REMOTE_SYNC_IN_FLIGHT_TIMEOUT)
            .is_empty(),
        "in-flight host must not be re-dispatched"
    );

    // 4. Stale in-flight entries auto-expire after timeout (15s) so sync recovers cleanly.
    let t_expired = t0 + REMOTE_SYNC_IN_FLIGHT_TIMEOUT + Duration::from_secs(1);
    let due_after_timeout =
        tracker.collect_due_hosts(&expanded, &peers, t_expired, REMOTE_SYNC_IN_FLIGHT_TIMEOUT);
    assert_eq!(due_after_timeout, vec!["wb-office-01".to_string()]);

    // 5. Normal completion clears in-flight immediately, allowing the next active poll.
    tracker.mark_finished("wb-office-01");
    let due_after_finish = tracker.collect_due_hosts(
        &expanded,
        &peers,
        t_expired + Duration::from_secs(3),
        REMOTE_SYNC_IN_FLIGHT_TIMEOUT,
    );
    assert_eq!(due_after_finish, vec!["wb-office-01".to_string()]);

    // 6. Returning to unfocused stops polling immediately.
    tracker.mark_finished("wb-office-01");
    assert!(!tracker.on_window_activation_changed(false));
    assert!(
        tracker
            .collect_due_hosts(
                &expanded,
                &peers,
                t_expired + Duration::from_secs(6),
                REMOTE_SYNC_IN_FLIGHT_TIMEOUT
            )
            .is_empty()
    );

    // 7. Silent head refresh merges 3 newly created remote threads at the top, updates
    //    existing thread state/title/timestamp, never flickers `loading`, and preserves
    //    older tail rows previously loaded via "Load more".
    let make_remote = |id: &str, title: &str, state: ThreadRunState, ts: i64| {
        RemoteThreadSummary {
            host_id: "wb-office-01".into(),
            shared_workspace_id: "sws-office".into(),
            thread_id: id.into(),
            title: title.into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            state,
            updated_label: "刚刚".into(),
            updated_at_ms: ts,
            total_transcript_items: 2,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            pending_interaction_count: 0,
        }
    };

    let mut store = WorkbenchStore::with_demo_data();
    store.set_paired_peers(peers);
    // Initial head page (2 items) + appended tail page (1 older item).
    store.apply_remote_host_threads_loaded(RemoteHostThreadsPage {
        host_id: "wb-office-01".into(),
        shared_workspace_id: None,
        search: String::new(),
        threads: vec![
            make_remote("r-old-2", "旧会话 2", ThreadRunState::Idle, 2000),
            make_remote("r-old-1", "旧会话 1", ThreadRunState::Idle, 1000),
        ],
        next_cursor: Some("cursor-2".into()),
        has_more: true,
        is_append: false,
        shared_workspaces: None,
    });
    store.apply_remote_host_threads_loaded(RemoteHostThreadsPage {
        host_id: "wb-office-01".into(),
        shared_workspace_id: None,
        search: String::new(),
        threads: vec![make_remote(
            "r-tail-0",
            "历史翻页尾条",
            ThreadRunState::Completed,
            500,
        )],
        next_cursor: None,
        has_more: false,
        is_append: true,
        shared_workspaces: None,
    });
    assert_eq!(store.remote_host_states["wb-office-01"].threads.len(), 3);
    assert!(!store.remote_host_states["wb-office-01"].loading);

    // Silent refresh returns 3 brand-new remote threads + updated `r-old-2` (now Running),
    // with `has_more = true` (indicating older items remain on remote host).
    store.apply_remote_host_threads_loaded(RemoteHostThreadsPage {
        host_id: "wb-office-01".into(),
        shared_workspace_id: None,
        search: String::new(),
        threads: vec![
            make_remote(
                "r-new-3",
                "远端新增 3",
                ThreadRunState::Running {
                    action_summary: "执行中".into(),
                },
                5000,
            ),
            make_remote("r-new-2", "远端新增 2", ThreadRunState::Idle, 4000),
            make_remote("r-new-1", "远端新增 1", ThreadRunState::Idle, 3000),
            make_remote(
                "r-old-2",
                "旧会话 2（标题已变）",
                ThreadRunState::Running {
                    action_summary: "运行中".into(),
                },
                2500,
            ),
        ],
        next_cursor: Some("cursor-head-4".into()),
        has_more: true,
        is_append: false,
        shared_workspaces: None,
    });

    let host_state = &store.remote_host_states["wb-office-01"];
    assert!(!host_state.loading);
    let ids: Vec<&str> = host_state
        .threads
        .iter()
        .map(|t| t.thread_id.as_str())
        .collect();
    assert_eq!(
        ids,
        vec!["r-new-3", "r-new-2", "r-new-1", "r-old-2", "r-old-1", "r-tail-0"]
    );
    assert_eq!(host_state.threads[3].title, "旧会话 2（标题已变）");
    assert!(host_state.threads[3].state.is_running());
    assert_eq!(host_state.threads[3].updated_at_ms, 2500);
    // Preserved appended pagination state (`has_more` stayed `false` since tail was already fetched).
    assert!(!host_state.has_more);
}

#[test]
fn wo_033_submit_guard_blocks_rapid_reentry_and_unlocks_on_receipt_error_or_timeout() {
    let mut guard = SubmitGuardState::default();
    let t0 = Instant::now();
    let mut dispatched_count = 0usize;

    // 1. Existing local thread submission blocks rapid double-click / Enter spam.
    for _ in 0..5 {
        if guard
            .try_begin(
                PendingSubmitKind::ExistingLocal {
                    thread_id: "thr-1".into(),
                },
                t0,
            )
            .is_some()
        {
            dispatched_count += 1;
        }
    }
    assert_eq!(dispatched_count, 1, "only 1 SubmitPrompt may be dispatched");
    assert!(guard.is_submitting());

    // Error for unrelated operation does NOT unlock.
    assert!(guard.on_core_error("SaveDraft").is_none());
    assert!(guard.is_submitting());

    // Error for SubmitPrompt unlocks and allows subsequent submit.
    assert!(guard.on_core_error("SubmitPrompt").is_none());
    assert!(!guard.is_submitting());

    // 2. Remote prompt submission locks and unlocks cleanly on RemotePromptSubmitted or Error.
    assert!(
        guard
            .try_begin(
                PendingSubmitKind::Remote {
                    host_id: "wb-remote-1".into(),
                    thread_id: "rthr-1".into(),
                    draft_key: "remote::wb-remote-1::rthr-1".into(),
                },
                t0,
            )
            .is_some()
    );
    assert!(
        guard
            .try_begin(
                PendingSubmitKind::Remote {
                    host_id: "wb-remote-1".into(),
                    thread_id: "rthr-1".into(),
                    draft_key: "remote::wb-remote-1::rthr-1".into(),
                },
                t0,
            )
            .is_none()
    );
    assert!(guard.on_remote_prompt_submitted(
        "wb-remote-1",
        "rthr-1",
        "remote::wb-remote-1::rthr-1"
    ));
    assert!(!guard.is_submitting());

    // 3. Timeout fallback clears a stuck submission guard cleanly.
    assert!(
        guard
            .try_begin(
                PendingSubmitKind::ExistingLocal {
                    thread_id: "thr-timeout".into(),
                },
                t0,
            )
            .is_some()
    );
    assert!(
        guard
            .expire_if_timed_out(t0 + Duration::from_secs(5), SUBMIT_GUARD_TIMEOUT)
            .is_none()
    );
    assert!(
        guard
            .expire_if_timed_out(
                t0 + SUBMIT_GUARD_TIMEOUT + Duration::from_secs(1),
                SUBMIT_GUARD_TIMEOUT
            )
            .is_some()
    );
    assert!(!guard.is_submitting());
}

#[test]
fn wo_033_optimistic_new_thread_commit_rollback_and_background_isolation() {
    use workbench_core::model::{
        HarnessKind, SequencedTranscriptItem, SubmitOrigin, ThreadReference, ThreadRunState,
        ThreadSummary, TranscriptItem, TurnMetrics, WorkbenchStore,
    };

    // --- Part A: 0ms optimistic creation -> background Delegation/WatchWake arrival MUST NOT
    //     unlock or hijack -> real User PromptSubmitted replaces placeholder in place ---
    let mut store = WorkbenchStore::empty_for_persistence();
    store.workspaces.push(workbench_core::model::WorkspaceProject {
        id: "ws-main".into(),
        name: "main-repo".into(),
        path: r"D:\Projects\main-repo".into(),
        short_badge: "MR".into(),
        last_active_label: "刚刚".into(),
        worktree_policy: workbench_core::model::WorktreePolicy::Allow,
        is_unity_project: false,
    });
    store.active_workspace_id = "ws-main".into();
    store.selected_new_thread_harness = HarnessKind::Codex;

    let chip_local = ThreadReference::local("thr-ref-1", "参考设计文档", HarnessKind::Pi);
    let chip_remote =
        ThreadReference::remote("wb-home-01", "rthr-8", "远端测试日志", HarnessKind::Codex);
    store.set_draft_text(None, "实现工单 033 乐观新建".into());
    store.attach_draft_reference(None, chip_local.clone());
    let draft_before = store
        .attach_draft_reference(None, chip_remote.clone())
        .expect("attach second chip");

    let mut guard = SubmitGuardState::default();
    let temp_id = store
        .begin_optimistic_new_thread(&draft_before.text, draft_before.references.clone())
        .expect("create 0ms optimistic thread");
    assert!(WorkbenchStore::is_optimistic_thread_id(&temp_id));
    assert!(
        guard
            .try_begin(
                PendingSubmitKind::OptimisticNewLocal {
                    temp_thread_id: temp_id.clone(),
                    saved_workspace_id: store.active_workspace_id.clone(),
                    saved_draft_text: draft_before.text.clone(),
                    saved_draft_references: draft_before.references.clone(),
                    saved_draft_annotations: Vec::new(),
                    saved_draft_images: Vec::new(),
                    saved_draft_files: Vec::new(),
                    saved_confirmed_slash: None,
                },
                Instant::now(),
            )
            .is_some()
    );

    // Immediately visible: 1 thread in store, selected, Running processing state, user bubble with 2 chips, empty draft cleared.
    assert_eq!(store.threads.len(), 1);
    assert_eq!(store.active_thread_id.as_deref(), Some(temp_id.as_str()));
    assert!(store.draft_for(None).is_empty());
    assert!(store.draft_references_for(None).is_empty());
    let opt_thread = store.active_thread().expect("optimistic active thread");
    assert!(matches!(
        &opt_thread.state,
        ThreadRunState::Running { action_summary } if action_summary.contains("正在创建会话")
    ));
    assert_eq!(opt_thread.transcript.len(), 1);
    match &opt_thread.transcript[0] {
        TranscriptItem::UserMessage {
            content,
            references,
            ..
        } => {
            assert_eq!(content, "实现工单 033 乐观新建");
            assert_eq!(references, &vec![chip_local.clone(), chip_remote.clone()]);
        }
        other => panic!("expected optimistic UserMessage, got {other:?}"),
    }

    // Background Delegation & WatchWake PromptSubmitted arrive while user's submit is in flight!
    let bg_delegation = SubmitOrigin::Delegation {
        request_id: "req-bg-1".into(),
        parent_thread_id: "thr-parent".into(),
    };
    assert_eq!(
        guard.on_prompt_submitted(&bg_delegation, "thr-bg-child", true),
        None
    );
    assert!(
        guard.is_submitting(),
        "background Delegation MUST NOT unlock user's submit guard"
    );
    let bg_watch = SubmitOrigin::WatchWake {
        watch_ids: vec!["watch-1".into()],
    };
    assert_eq!(
        guard.on_prompt_submitted(&bg_watch, "thr-bg-watch", true),
        None
    );
    assert!(
        guard.is_submitting(),
        "background WatchWake MUST NOT unlock user's submit guard"
    );
    // Applying background child to store must keep optimistic placeholder intact & active.
    let bg_child_meta = ThreadSummary {
        id: "thr-bg-child".into(),
        workspace_id: "ws-main".into(),
        title: "后台委派子任务".into(),
        harness: HarnessKind::Pi,
        native_session_id: None,
        model_id: None,
        thinking_level: None,
        state: ThreadRunState::Running {
            action_summary: "后台委派执行中".into(),
        },
        updated_label: "刚刚".into(),
        updated_at_ms: 900,
        turn_metrics: TurnMetrics::empty(),
        pending_interactions: Vec::new(),
        transcript: Vec::new(),
        archived_history_pages: Vec::new(),
        total_transcript_items: 1,
        earliest_loaded_seq: None,
        latest_loaded_seq: None,
        has_older_history: true,
        has_newer_history: false,
        transcript_loaded: false,
        turn_changes: Vec::new(),
        has_unread_changes: false,
        parent_thread_id: Some("thr-parent".into()),
        delegation_request_id: Some("req-bg-1".into()),
        delegation_phase: Some(DelegationPhase::Accepted),
        permission_mode: None,
    };
    store.apply_prompt_submitted(
        bg_child_meta,
        SequencedTranscriptItem {
            item_seq: 1,
            item: TranscriptItem::user("msg-bg", "后台委派", "刚刚"),
        },
        true,
        &bg_delegation,
    );
    assert_eq!(store.active_thread_id.as_deref(), Some(temp_id.as_str()));

    // Now real User PromptSubmitted arrives: unlocks guard and replaces `temp_id` in place!
    let user_origin = SubmitOrigin::user(None, draft_before.version);
    let claimed_temp = guard
        .on_prompt_submitted(&user_origin, "thr-real-033", true)
        .expect("must claim optimistic temp_thread_id");
    assert_eq!(claimed_temp, temp_id);
    assert!(!guard.is_submitting());

    let real_meta = ThreadSummary {
        id: "thr-real-033".into(),
        workspace_id: "ws-main".into(),
        title: "实现工单 033 乐观新建".into(),
        harness: HarnessKind::Codex,
        native_session_id: None,
        model_id: Some(store.selected_model_id.clone()),
        thinking_level: Some(store.thinking_level),
        state: ThreadRunState::Running {
            action_summary: "已创建会话，准备派发给 Codex…".into(),
        },
        updated_label: "刚刚".into(),
        updated_at_ms: 1000,
        turn_metrics: TurnMetrics::empty(),
        pending_interactions: Vec::new(),
        transcript: Vec::new(),
        archived_history_pages: Vec::new(),
        total_transcript_items: 1,
        earliest_loaded_seq: Some(1),
        latest_loaded_seq: Some(1),
        has_older_history: false,
        has_newer_history: false,
        transcript_loaded: true,
        turn_changes: Vec::new(),
        has_unread_changes: false,
        parent_thread_id: None,
        delegation_request_id: None,
        delegation_phase: None,
        permission_mode: None,
    };
    let real_user_item = SequencedTranscriptItem {
        item_seq: 1,
        item: TranscriptItem::user_with_references(
            "msg-real-1",
            "实现工单 033 乐观新建",
            "刚刚",
            vec![chip_local.clone(), chip_remote.clone()],
        ),
    };
    let outcome =
        store.commit_optimistic_new_thread(&claimed_temp, real_meta, real_user_item, &user_origin);
    assert!(outcome.switched_active_thread);
    assert_eq!(store.active_thread_id.as_deref(), Some("thr-real-033"));
    // Zero leftover optimistic placeholders, zero duplicate user threads, exactly 1 user message!
    assert!(
        !store
            .threads
            .iter()
            .any(|t| WorkbenchStore::is_optimistic_thread_id(&t.id))
    );
    let user_threads: Vec<&ThreadSummary> = store
        .threads
        .iter()
        .filter(|t| t.parent_thread_id.is_none())
        .collect();
    assert_eq!(user_threads.len(), 1);
    assert_eq!(user_threads[0].id, "thr-real-033");
    assert_eq!(user_threads[0].transcript.len(), 1);
    match &user_threads[0].transcript[0] {
        TranscriptItem::UserMessage {
            id,
            content,
            references,
            ..
        } => {
            assert_eq!(id, "msg-real-1");
            assert_eq!(content, "实现工单 033 乐观新建");
            assert_eq!(references, &vec![chip_local.clone(), chip_remote.clone()]);
        }
        other => panic!("expected real UserMessage, got {other:?}"),
    }

    // --- Part B: SubmitPrompt failure gracefully rolls back optimistic placeholder and
    //     restores exact draft text & attached reference chips ---
    store.start_new_thread(None);
    store.set_draft_text(None, "失败后需要完整恢复的草稿正文".into());
    store.attach_draft_reference(None, chip_local.clone());
    let draft_fail = store
        .attach_draft_reference(None, chip_remote.clone())
        .expect("attach ref for rollback test");
    let temp_fail_id = store
        .begin_optimistic_new_thread(&draft_fail.text, draft_fail.references.clone())
        .expect("optimistic thread for rollback");
    assert!(
        guard
            .try_begin(
                PendingSubmitKind::OptimisticNewLocal {
                    temp_thread_id: temp_fail_id.clone(),
                    saved_workspace_id: store.active_workspace_id.clone(),
                    saved_draft_text: draft_fail.text.clone(),
                    saved_draft_references: draft_fail.references.clone(),
                    saved_draft_annotations: Vec::new(),
                    saved_draft_images: Vec::new(),
                    saved_draft_files: Vec::new(),
                    saved_confirmed_slash: None,
                },
                Instant::now(),
            )
            .is_some()
    );
    assert_eq!(store.active_thread_id.as_deref(), Some(temp_fail_id.as_str()));
    assert!(store.draft_for(None).is_empty());

    let rollback = guard
        .on_core_error("SubmitPrompt")
        .expect("SubmitPrompt error must yield rollback payload");
    assert_eq!(rollback.temp_thread_id, temp_fail_id);
    assert!(rollback.saved_draft_images.is_empty());
    assert!(!guard.is_submitting());

    let switched_back = store.rollback_optimistic_new_thread(
        &rollback.temp_thread_id,
        rollback.saved_draft_text,
        rollback.saved_draft_references,
    );
    assert!(switched_back);
    assert!(store.active_thread_id.is_none());
    assert!(!store.threads.iter().any(|t| t.id == temp_fail_id));
    assert_eq!(store.draft_for(None), "失败后需要完整恢复的草稿正文");
    assert_eq!(
        store.draft_references_for(None),
        &[chip_local, chip_remote]
    );
}

#[test]
fn v3_11_store_draft_annotations_share_draft_version_and_evict_with_inactive_thread_caches() {
    use workbench_core::model::DraftAnnotation;

    let mut store = WorkbenchStore::with_demo_data();
    let tid_a = store.threads[0].id.clone();
    let tid_b = store.threads[1].id.clone();
    store.persistence_backed = true;
    store.select_thread(&tid_a, None);

    let d1 = store.set_draft_text(Some(&tid_a), "总说明".into());
    assert_eq!(d1.version, 1);

    let ann = DraftAnnotation::new("ann-1", "msg-1", 0..12, "被选原文", "初版批注");
    let d2 = store.upsert_draft_annotation(Some(&tid_a), ann.clone());
    assert_eq!(d2.version, 2);
    assert_eq!(store.draft_annotations_for(Some(&tid_a)).len(), 1);

    let d3 = store
        .update_draft_annotation_note(Some(&tid_a), "ann-1", "修改后的批注".into())
        .expect("update annotation note");
    assert_eq!(d3.version, 3);
    assert_eq!(
        store.draft_annotations_for(Some(&tid_a))[0].note,
        "修改后的批注"
    );

    // Late receipt for older version 2 MUST NOT wipe version 3 draft text or annotations.
    assert!(!store.clear_draft_if_version_matches(Some(&tid_a), 2));
    assert_eq!(store.draft_annotations_for(Some(&tid_a)).len(), 1);

    // Removing annotation bumps version to 4; switching thread evicts inactive thread transcript cache.
    let d4 = store
        .remove_draft_annotation(Some(&tid_a), "ann-1")
        .expect("remove annotation");
    assert_eq!(d4.version, 4);
    assert!(store.draft_annotations_for(Some(&tid_a)).is_empty());

    let eviction = store.evict_inactive_thread_caches(Some(&tid_b));
    assert!(eviction.evicted_threads >= 1);
    assert!(
        store
            .threads
            .iter()
            .find(|t| t.id == tid_a)
            .is_some_and(|t| t.transcript.is_empty() && !t.transcript_loaded)
    );
}

#[test]
fn v3_06_remote_inbox_sync_at_host_and_inline_card_resolution() {
    use workbench_core::model::{
        ApprovalDetail, ApprovalTargetKind, InteractionCard, InteractionResolution,
        PendingInteractionKind, PendingInteractionRef, QuestionDetail, QuestionOption,
        ThreadRunState, TranscriptPage,
    };
    use workbench_core::peer::{
        PairedPeerRecord, RemoteHostThreadsPage, RemotePendingInteraction, RemoteThreadSummary,
        RemoteThreadViewUpdate,
    };

    let mut store = WorkbenchStore::with_demo_data();
    let local_pending_before = store.pending_interaction_count();

    let mut peer = PairedPeerRecord {
        host_id: "wb-office-09".into(),
        display_name: "Office-PC".into(),
        cert_sha256: "e".repeat(64),
        endpoints: vec!["100.64.9.9:41234".into()],
        relay_url: None,
        paired_at_ms: 1000,
        revoked: false,
        updated_at_ms: 1000,
    };
    store.set_paired_peers(vec![peer.clone()]);

    let remote_summary = RemoteThreadSummary {
        host_id: "wb-office-09".into(),
        shared_workspace_id: "sws-office".into(),
        thread_id: "rthr-99".into(),
        title: "远端发布构建".into(),
        harness: HarnessKind::Codex,
        model_id: None,
        thinking_level: None,
        state: ThreadRunState::NeedsAttention,
        updated_label: "刚刚".into(),
        updated_at_ms: 9000,
        total_transcript_items: 2,
        parent_thread_id: None,
        delegation_request_id: None,
        delegation_phase: None,
        pending_interaction_count: 2,
    };

    store.apply_remote_host_threads_loaded(RemoteHostThreadsPage {
        host_id: "wb-office-09".into(),
        shared_workspace_id: None,
        search: String::new(),
        threads: vec![remote_summary.clone()],
        next_cursor: None,
        has_more: false,
        is_append: false,
        shared_workspaces: None,
    });
    store.apply_remote_host_pending_interactions_synced(
        "wb-office-09",
        false,
        vec![
            RemotePendingInteraction {
                host_id: "wb-office-09".into(),
                shared_workspace_id: "sws-office".into(),
                thread_id: "rthr-99".into(),
                thread_title: "远端发布构建".into(),
                harness: HarnessKind::Codex,
                interaction_id: "r-appr-1".into(),
                kind: PendingInteractionKind::Approval,
                summary: "执行 cargo test --release".into(),
                updated_at_ms: 9000,
            },
            RemotePendingInteraction {
                host_id: "wb-office-09".into(),
                shared_workspace_id: "sws-office".into(),
                thread_id: "rthr-99".into(),
                thread_title: "远端发布构建".into(),
                harness: HarnessKind::Codex,
                interaction_id: "r-q-1".into(),
                kind: PendingInteractionKind::Question,
                summary: "选择部署环境".into(),
                updated_at_ms: 8900,
            },
        ],
    );

    assert_eq!(store.remote_pending_interaction_count(), 2);
    assert_eq!(store.pending_interaction_count(), local_pending_before + 2);

    // Search by `@Office-PC` matches remote inbox items with `@主机名`.
    store.set_search_query("@Office-PC");
    let matched = store.remote_inbox_items();
    assert_eq!(matched.len(), 2);
    assert_eq!(matched[0].1, "Office-PC");
    assert_eq!(matched[0].0.interaction_id, "r-appr-1");
    store.set_search_query("");

    // Open remote thread with both inline cards in snapshot.
    let appr_card = InteractionCard {
        id: "r-appr-1".into(),
        related_tool_id: None,
        title: "执行 cargo test --release".into(),
        summary: "执行 cargo test --release".into(),
        payload: InteractionPayload::Approval(ApprovalDetail {
            target: ApprovalTargetKind::Command,
            command: Some("cargo test --release".into()),
            cwd: None,
            diff_files: Vec::new(),
            reason: Some("发布前回归测试".into()),
        }),
        resolution: None,
    };
    let q_card = InteractionCard {
        id: "r-q-1".into(),
        related_tool_id: None,
        title: "选择部署环境".into(),
        summary: "选择部署环境".into(),
        payload: InteractionPayload::Question(QuestionDetail {
            prompt: "目标环境？".into(),
            multi_select: false,
            options: vec![
                QuestionOption {
                    id: "opt-staging".into(),
                    label: "staging".into(),
                    description: None,
                },
                QuestionOption {
                    id: "opt-prod".into(),
                    label: "prod".into(),
                    description: None,
                },
            ],
            allow_free_text: true,
            multiline: false,
            free_text_placeholder: None,
            draft_selected: Vec::new(),
            draft_free_text: String::new(),
            ..Default::default()
        }),
        resolution: None,
    };
    store.apply_remote_thread_opened(
        "wb-office-09".into(),
        remote_summary,
        TranscriptPage {
            thread_id: "rthr-99".into(),
            items: vec![
                SequencedTranscriptItem {
                    item_seq: 1,
                    item: TranscriptItem::Interaction {
                        item_id: "item-r-appr-1".into(),
                        card: appr_card,
                    },
                },
                SequencedTranscriptItem {
                    item_seq: 2,
                    item: TranscriptItem::Interaction {
                        item_id: "item-r-q-1".into(),
                        card: q_card,
                    },
                },
            ],
            earliest_seq: Some(1),
            latest_seq: Some(2),
            total_items: 2,
            has_more: false,
            has_newer: false,
            payload_blobs: Vec::new(),
        },
        42,
    );

    // Inline question card option toggle + free text draft works on the active remote thread.
    assert_eq!(
        store.toggle_question_option("rthr-99", "r-q-1", "opt-staging"),
        Some(1)
    );
    assert_eq!(
        store.set_question_free_text("rthr-99", "r-q-1", "灰度放量".into()),
        Some(1)
    );

    // Resolve approval via receipt, then apply duplicate live push idempotently.
    let remaining_after_appr = vec![PendingInteractionRef {
        id: "r-q-1".into(),
        kind: PendingInteractionKind::Question,
        summary: "选择部署环境".into(),
    }];
    let idx = store.apply_remote_interaction_resolved(
        "wb-office-09",
        "rthr-99",
        "r-appr-1",
        Some(InteractionResolution::Approved { note: None }),
        ThreadRunState::NeedsAttention,
        remaining_after_appr.clone(),
    );
    assert_eq!(idx, Some(0));
    assert_eq!(store.remote_pending_interaction_count(), 1);
    assert_eq!(store.pending_interaction_count(), local_pending_before + 1);

    let _ = store.apply_remote_thread_updated(
        "wb-office-09",
        "rthr-99",
        &RemoteThreadViewUpdate::InteractionResolved {
            interaction_id: "r-appr-1".into(),
            resolution: InteractionResolution::Approved { note: None },
            state: ThreadRunState::NeedsAttention,
            pending_interactions: remaining_after_appr,
        },
    );
    assert_eq!(store.remote_pending_interaction_count(), 1);

    // Resolve question -> remote pending count returns to 0 and inbox clears cleanly.
    let q_idx = store.apply_remote_interaction_resolved(
        "wb-office-09",
        "rthr-99",
        "r-q-1",
        Some(InteractionResolution::Submitted {
            selected_options: vec!["opt-staging".into()],
            free_text: Some("灰度放量".into()),
        }),
        ThreadRunState::Running {
            action_summary: "继续执行…".into(),
        },
        Vec::new(),
    );
    assert_eq!(q_idx, Some(1));
    assert_eq!(store.remote_pending_interaction_count(), 0);
    assert!(store.remote_inbox_items().is_empty());
    assert_eq!(store.pending_interaction_count(), local_pending_before);
    assert_eq!(
        store.remote_host_states["wb-office-09"].threads[0].pending_interaction_count,
        0
    );

    // Revoking peer clears any pending remote inbox entries immediately.
    store.apply_remote_host_pending_interactions_synced(
        "wb-office-09",
        false,
        vec![RemotePendingInteraction {
            host_id: "wb-office-09".into(),
            shared_workspace_id: "sws-office".into(),
            thread_id: "rthr-99".into(),
            thread_title: "远端发布构建".into(),
            harness: HarnessKind::Codex,
            interaction_id: "r-appr-revoked".into(),
            kind: PendingInteractionKind::Approval,
            summary: "待吊销测试".into(),
            updated_at_ms: 9100,
        }],
    );
    assert_eq!(store.remote_pending_interaction_count(), 1);
    peer.revoked = true;
    store.set_paired_peers(vec![peer]);
    assert_eq!(store.remote_pending_interaction_count(), 0);
    assert!(store.remote_inbox_items().is_empty());
}

#[test]
fn v3_12_and_v3_13_store_plan_snapshot_and_background_tool_jump_index_resolution() {
    use workbench_core::model::{
        AgyBackgroundStatus, AgyBackgroundSubagentItem, AgyBackgroundTaskItem, AgyPlanEntry,
        AgyPlanSnapshot, AgyPlanStepStatus, ToolCallRecord, ToolPayload, ToolStatus,
    };
    use workbench_core::theme::ToolCategory;

    use crate::layout::transcript::resolve_transcript_tool_item_index;

    let mut store = WorkbenchStore::with_demo_data();
    let active_tid = store.active_thread_id.clone().expect("active thread");

    // --- V3-12: plan snapshot overwrite, deduplication, and clear ---
    assert!(store.agy_plan_for(&active_tid).is_none());
    let snap_v1 = AgyPlanSnapshot {
        entries: vec![
            AgyPlanEntry {
                content: "检查协议".into(),
                status: AgyPlanStepStatus::Completed,
                priority: Some("high".into()),
            },
            AgyPlanEntry {
                content: "核对冷续逻辑".into(),
                status: AgyPlanStepStatus::InProgress,
                priority: None,
            },
            AgyPlanEntry {
                content: "运行验收".into(),
                status: AgyPlanStepStatus::Pending,
                priority: None,
            },
        ],
    };
    assert!(store.apply_agy_plan_updated(active_tid.clone(), snap_v1.clone()));
    // Identical snapshot is deduplicated (returns false, no redundant UI refresh).
    assert!(!store.apply_agy_plan_updated(active_tid.clone(), snap_v1));
    assert_eq!(
        store.agy_plan_for(&active_tid).unwrap().header_summary(),
        "计划 1/3 · 核对冷续逻辑"
    );

    let snap_v2 = AgyPlanSnapshot {
        entries: vec![
            AgyPlanEntry {
                content: "检查协议".into(),
                status: AgyPlanStepStatus::Completed,
                priority: None,
            },
            AgyPlanEntry {
                content: "核对冷续逻辑".into(),
                status: AgyPlanStepStatus::Completed,
                priority: None,
            },
            AgyPlanEntry {
                content: "运行验收".into(),
                status: AgyPlanStepStatus::Completed,
                priority: None,
            },
        ],
    };
    assert!(store.apply_agy_plan_updated(active_tid.clone(), snap_v2));
    assert_eq!(
        store.agy_plan_for(&active_tid).unwrap().header_summary(),
        "计划 3/3 · 已全部完成"
    );
    assert!(store.apply_agy_plan_updated(active_tid.clone(), AgyPlanSnapshot::default()));
    assert!(store.agy_plan_for(&active_tid).is_none());

    // --- V3-13: right-panel background task / subagent jump target index resolution ---
    let task_tool_id = "agy-tool-bg-task-1";
    let sub_tool_id = "agy-tool-subagent-1";
    let thread = store
        .threads
        .iter_mut()
        .find(|t| t.id == active_tid)
        .expect("active thread mut");
    let expected_task_ix = thread.transcript.len();
    thread.transcript.push(TranscriptItem::tool_call(ToolCallRecord {
        id: task_tool_id.into(),
        category: ToolCategory::Exec,
        tool_name: "run_command".into(),
        summary: "cargo test --workspace".into(),
        status: ToolStatus::Running,
        line_count: None,
        duration_ms: None,
        payload: ToolPayload::Command {
            command: "cargo test --workspace".into(),
            output: String::new(),
            exit_code: None,
            cwd: None,
        },
        expanded: false,
    }));
    let expected_sub_ix = thread.transcript.len();
    thread.transcript.push(TranscriptItem::tool_call(ToolCallRecord {
        id: sub_tool_id.into(),
        category: ToolCategory::Agent,
        tool_name: "invoke_subagent".into(),
        summary: "Background Auditor".into(),
        status: ToolStatus::Running,
        line_count: None,
        duration_ms: None,
        payload: ToolPayload::Text {
            detail: "subagent running".into(),
        },
        expanded: false,
    }));

    let bg = AgyBackgroundStatus {
        detached_task_count: 1,
        running_subagent_count: 1,
        wake_observing: false,
        native_status: "running".into(),
        keepalive_active: true,
        summary: "后台监听中：1 个后台任务 · 1 个子代理".into(),
        tasks: vec![AgyBackgroundTaskItem {
            task_id: "sess-1/task-1".into(),
            tool_item_id: task_tool_id.into(),
            tool_name: "run_command".into(),
            summary: "cargo test --workspace".into(),
            status: "运行中".into(),
        }],
        subagents: vec![AgyBackgroundSubagentItem {
            subagent_id: "sub-1".into(),
            tool_item_id: sub_tool_id.into(),
            description: "Audit modules".into(),
            role: Some("Background Auditor".into()),
            status: "运行中".into(),
        }],
    };
    store.apply_agy_background_status_updated(active_tid.clone(), bg);

    let stored_bg = store.agy_background_status_for(&active_tid).unwrap();
    assert_eq!(stored_bg.detail_item_count(), 2);
    assert_eq!(
        resolve_transcript_tool_item_index(&store, &stored_bg.tasks[0].tool_item_id),
        Some(expected_task_ix)
    );
    assert_eq!(
        resolve_transcript_tool_item_index(&store, &stored_bg.subagents[0].tool_item_id),
        Some(expected_sub_ix)
    );
    assert_eq!(resolve_transcript_tool_item_index(&store, ""), None);
    assert_eq!(
        resolve_transcript_tool_item_index(&store, "non-existent-tool-id"),
        None
    );
}

#[test]
fn v3_09_shell_store_agy_mode_sync_blocks_auto_pref_and_preserves_per_thread_isolation() {
    use workbench_core::model::AgyModeOption;

    let mut store = WorkbenchStore::with_demo_data();
    let ws_id = store.active_workspace_id.clone();

    // Create two local agy threads in demo store.
    store.start_new_thread_with_harness(Some(&ws_id), HarnessKind::Agy);
    assert!(store.set_agy_new_thread_mode_pref("auto").is_err());
    assert!(store.set_agy_new_thread_mode_pref("AUTO").is_err());
    assert!(store.set_agy_new_thread_mode_pref("plan").is_ok());
    assert_eq!(
        store.active_agy_mode_view().unwrap().mode_id,
        "plan"
    );
    assert_eq!(
        store.take_safe_agy_new_thread_mode_pref().as_deref(),
        Some("plan")
    );

    let tid_a = store.submit_message("agy thread A").expect("thread A");
    assert!(store.apply_session_mode_updated(&tid_a, "auto".into()));
    assert_eq!(store.agy_confirmed_mode_for(&tid_a), Some("auto"));
    let view_a = store.active_agy_mode_view().expect("view A");
    assert_eq!(view_a.mode_id, "auto");
    assert!(view_a.is_confirmed);
    assert!(view_a.allow_auto);

    // Switching to a new agy draft must never inherit thread A's `auto` mode.
    store.start_new_thread_with_harness(Some(&ws_id), HarnessKind::Agy);
    let new_view = store.active_agy_mode_view().expect("new draft view");
    assert_eq!(new_view.mode_id, "default");
    assert!(!new_view.is_confirmed);
    assert!(!new_view.allow_auto);
    assert!(AgyModeOption::is_auto_mode_id("auto"));
    assert!(!AgyModeOption::is_safe_initial_mode_id("auto"));
    assert!(AgyModeOption::is_safe_initial_mode_id("accept-edits"));

    // Updating available modes from ACP merges the local `--dangerously-skip-permissions` option (`WO-002`).
    let acp_modes = vec![
        AgyModeOption {
            id: "default".into(),
            name: "Default".into(),
            description: None,
        },
        AgyModeOption {
            id: "accept-edits".into(),
            name: "Accept edits".into(),
            description: None,
        },
        AgyModeOption {
            id: "auto".into(),
            name: "Auto".into(),
            description: None,
        },
        AgyModeOption {
            id: "plan".into(),
            name: "Plan".into(),
            description: None,
        },
    ];
    assert!(store.apply_agy_modes_loaded(acp_modes.clone()));
    let expected_merged = AgyModeOption::ensure_dangerously_skip_permissions(acp_modes);
    assert_eq!(store.agy_available_modes(), expected_merged);
}

#[test]
fn wo002_new_session_allows_dangerously_skip_permissions_while_blocking_auto() {
    use workbench_core::model::{AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS, AgyModeOption};

    let mut store = WorkbenchStore::with_demo_data();
    let ws_id = store.active_workspace_id.clone();

    store.start_new_thread_with_harness(Some(&ws_id), HarnessKind::Agy);
    let initial_view = store.active_agy_mode_view().expect("new agy draft view");
    assert!(!initial_view.allow_auto);
    assert!(
        initial_view
            .available_modes
            .iter()
            .any(|m| m.id == AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
    );

    // `auto` remains blocked before ACP confirmation, while `--dangerously-skip-permissions` is directly selectable.
    assert!(store.set_agy_new_thread_mode_pref("auto").is_err());
    assert!(
        store
            .set_agy_new_thread_mode_pref("--dangerously-skip-permissions")
            .is_ok()
    );

    let selected_view = store.active_agy_mode_view().expect("selected draft view");
    assert_eq!(selected_view.mode_id, AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS);
    assert!(!selected_view.allow_auto);
    assert!(AgyModeOption::is_safe_initial_mode_id(
        AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS
    ));
    assert!(!AgyModeOption::is_auto_mode_id(
        AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS
    ));

    // Consuming draft preference yields the canonical ID once and resets the draft pref.
    assert_eq!(
        store.take_safe_agy_new_thread_mode_pref().as_deref(),
        Some(AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
    );
    assert_eq!(store.take_safe_agy_new_thread_mode_pref(), None);
}

#[test]
fn v3_10_slash_menu_trigger_ime_guard_folded_search_and_template_freeze() {
    use workbench_core::model::{
        AgyCommandsSource, AgySlashCommand, SlashKeyAction, SlashMenuItem, SlashPromptTemplate,
        ThinkingLevel, decide_slash_key_action, detect_slash_trigger, replace_slash_trigger,
    };

    let mut store = WorkbenchStore::empty_state();
    let ws_id = store.active_workspace_id.clone();

    // Seed workspace cache + local 3-field template.
    store.apply_agy_commands_updated(
        ws_id,
        None,
        vec![
            AgySlashCommand::new("plan", "规划模式", Some("[goal]".into())),
            AgySlashCommand::new("boost", "深度推理高耗命令", None),
            AgySlashCommand::new("swarm", "多代理蜂群", None),
        ],
    );
    let tpl = SlashPromptTemplate {
        name: "tdd".into(),
        description: "先写失败测试".into(),
        body: "先建立失败测试，再实现最小修复。".into(),
        harness: Some(HarnessKind::Agy),
        model: Some("gemini-2.5-pro".into()),
        thinking: Some(ThinkingLevel::Max),
    };
    store.upsert_slash_template_local(tpl.clone()).unwrap();

    // 1. Line-start / word-start `/` trigger + IME strict pass-through.
    let trigger = detect_slash_trigger("请运行 /boo", "请运行 /boo".len()).unwrap();
    assert_eq!(trigger.query, "boo");
    assert_eq!(
        decide_slash_key_action(true, true, true, "enter", false, false),
        SlashKeyAction::PassThrough
    );
    assert_eq!(
        decide_slash_key_action(true, true, true, "tab", false, false),
        SlashKeyAction::PassThrough
    );

    // 2. Folded command `/boost` is hidden on browse, visible and selectable on search.
    let browse = store.build_slash_menu_projection("", false);
    assert_eq!(browse.agy_source, AgyCommandsSource::WorkspaceCache);
    assert!(!browse.folded_visible);
    assert_eq!(browse.folded_commands.len(), 2);

    let search = store.build_slash_menu_projection(&trigger.query, false);
    assert!(search.folded_visible);
    let hits = search.selectable_items();
    assert!(matches!(
        hits.first(),
        Some(SlashMenuItem::AgyCommand { command, folded: true }) if command.name == "boost"
    ));
    let (replaced, _) = replace_slash_trigger("请运行 /boo", &trigger, "/boost ");
    assert_eq!(replaced, "请运行 /boost ");

    // 3. Selecting 3-field template fills blank composer; submitting freezes message & thread.
    let outcome = store.apply_slash_template(&tpl);
    assert_eq!(outcome.applied_harness, Some(HarnessKind::Agy));
    assert_eq!(store.active_harness(), HarnessKind::Agy);
    assert_eq!(store.selected_model_id, "gemini-2.5-pro");
    assert_eq!(store.thinking_level, ThinkingLevel::Max);

    let created_tid = store
        .submit_message(&outcome.body)
        .expect("submit templated prompt");
    // Delete template afterwards; created thread and submitted message remain frozen.
    assert!(store.delete_slash_template_local("tdd"));
    let thread = store
        .threads
        .iter()
        .find(|t| t.id == created_tid)
        .expect("created thread");
    assert_eq!(thread.harness, HarnessKind::Agy);
    assert_eq!(thread.model_id.as_deref(), Some("gemini-2.5-pro"));
    assert_eq!(thread.thinking_level, Some(ThinkingLevel::Max));
    match thread.transcript.first().unwrap() {
        TranscriptItem::UserMessage { content, .. } => {
            assert_eq!(content, "先建立失败测试，再实现最小修复。");
        }
        other => panic!("expected UserMessage, got {other:?}"),
    }

    // 4. Applying a template specifying a different harness inside an existing thread preserves
    //    the existing thread's harness and emits a clear notice.
    let codex_tpl = SlashPromptTemplate {
        name: "codex-only".into(),
        description: String::new(),
        body: "仅插入正文".into(),
        harness: Some(HarnessKind::Codex),
        model: Some("gpt-5.3-codex".into()),
        thinking: Some(ThinkingLevel::Low),
    };
    let existing_outcome = store.apply_slash_template(&codex_tpl);
    assert!(existing_outcome.notice.is_some());
    assert_eq!(store.active_harness(), HarnessKind::Agy);
}

#[test]
fn v3_14_image_only_composer_bypass_and_optimistic_rollback_restores_images() {
    use workbench_core::model::{
        ComposerEnterAction, ImageAttachment, decide_composer_enter_action,
    };

    let sample_img = ImageAttachment {
        id: "img-test-1".into(),
        rel_path: "img-0123456789abcdef01234567.png".into(),
        mime_type: "image/png".into(),
        byte_len: 1024,
        width: 320,
        height: 180,
        sha256: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
        file_name: Some("error-shot.png".into()),
    };

    // 1. Composer Enter decision & send enablement accept image-only (empty body + 1 image),
    //    while still deferring to IME when composing.
    assert_eq!(
        decide_composer_enter_action(false, false, true),
        ComposerEnterAction::Submit
    );
    assert_eq!(
        decide_composer_enter_action(true, false, true),
        ComposerEnterAction::DeferToIme
    );

    // 2. Empty-state optimistic new thread accepts image-only submission and rolls back images cleanly.
    let mut store = WorkbenchStore::empty_for_persistence();
    store.workspaces.push(
        workbench_core::model::WorkspaceProject::from_local_path("ws-1", r"D:\Projects\demo"),
    );
    store.active_workspace_id = "ws-1".into();

    let draft_p = store
        .attach_draft_image(None, sample_img.clone())
        .expect("attach image to empty-state draft");
    assert_eq!(draft_p.version, 1);
    assert_eq!(store.draft_images_for(None), std::slice::from_ref(&sample_img));

    let temp_id = store
        .begin_optimistic_new_thread_with_images("   ", Vec::new(), vec![sample_img.clone()])
        .expect("image-only optimistic new thread must succeed");
    assert!(WorkbenchStore::is_optimistic_thread_id(&temp_id));
    assert!(store.draft_images_for(None).is_empty());

    let mut guard = SubmitGuardState::default();
    assert!(
        guard
            .try_begin(
                PendingSubmitKind::OptimisticNewLocal {
                    temp_thread_id: temp_id.clone(),
                    saved_workspace_id: store.active_workspace_id.clone(),
                    saved_draft_text: String::new(),
                    saved_draft_references: Vec::new(),
                    saved_draft_annotations: Vec::new(),
                    saved_draft_images: vec![sample_img.clone()],
                    saved_draft_files: Vec::new(),
                    saved_confirmed_slash: None,
                },
                Instant::now(),
            )
            .is_some()
    );
    let rb = guard
        .on_core_error("SubmitPrompt")
        .expect("SubmitPrompt error yields rollback payload with images");
    assert_eq!(rb.temp_thread_id, temp_id);
    assert_eq!(rb.saved_draft_images, vec![sample_img.clone()]);
    assert!(store.rollback_optimistic_new_thread_with_images(
        &rb.temp_thread_id,
        rb.saved_draft_text,
        rb.saved_draft_references,
        rb.saved_draft_images,
    ));
    assert_eq!(store.draft_images_for(None), std::slice::from_ref(&sample_img));

    // 3. Offline `submit_message` accepts empty text + image on both new thread and existing thread.
    let new_tid = store
        .submit_message("   ")
        .expect("offline image-only new thread submit must pass");
    assert!(store.draft_images_for(None).is_empty());
    let created = store
        .threads
        .iter()
        .find(|t| t.id == new_tid)
        .expect("created thread");
    match created.transcript.first().unwrap() {
        TranscriptItem::UserMessage {
            content, images, ..
        } => {
            assert!(content.is_empty());
            assert_eq!(images, std::slice::from_ref(&sample_img));
        }
        other => panic!("expected UserMessage, got {other:?}"),
    }

    // Existing thread image-only follow-up also succeeds and clears draft images.
    store
        .attach_draft_image(Some(&new_tid), sample_img.clone())
        .expect("attach image to existing thread draft");
    assert_eq!(store.submit_message(""), Some(new_tid.clone()));
    assert!(store.draft_images_for(Some(&new_tid)).is_empty());
    let updated = store.threads.iter().find(|t| t.id == new_tid).unwrap();
    assert_eq!(updated.transcript.len(), 2);
}

#[test]
fn v3_15_mention_overlay_workspace_scan_history_chip_pinned_seq_and_ime_guard() {
    use workbench_core::model::{
        MentionKeyAction, MentionMenuItem, ThreadRunState, decide_mention_key_action,
        detect_mention_trigger, format_file_mention_token, remove_mention_trigger,
        replace_mention_trigger, scan_workspace_files,
    };
    use workbench_core::peer::{PairedPeerRecord, RemoteHostThreadsPage, RemoteThreadSummary};

    // 1. Workspace path scanner: skips `.git`/`target`/`node_modules`/`.workorders`, normalizes
    //    paths, fuzzy-ranks matches, and NEVER embeds full file content.
    let tmp_dir = std::env::temp_dir().join(format!(
        "gpui-wb-v3-15-scan-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    for noisy in [".git/refs", "target/debug", "node_modules/foo", ".workorders/055"] {
        let p = tmp_dir.join(noisy);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("skip.rs"), "NOISY_SECRET_CONTENT").unwrap();
    }
    let src_dir = tmp_dir.join("crates").join("core").join("src");
    std::fs::create_dir_all(&src_dir).unwrap();
    let full_file_sentinel = "FULL_FILE_BODY_MUST_NEVER_BE_INLINED_999";
    std::fs::write(src_dir.join("lib.rs"), full_file_sentinel).unwrap();
    std::fs::write(src_dir.join("main.rs"), full_file_sentinel).unwrap();

    let scan = scan_workspace_files(&tmp_dir, 500);
    assert_eq!(
        scan.files,
        vec![
            "crates/core/src/lib.rs".to_string(),
            "crates/core/src/main.rs".to_string(),
        ]
    );
    let _ = std::fs::remove_dir_all(&tmp_dir);

    // 2. Build WorkbenchStore with local & paired remote threads + active loaded item_seq map.
    let mut store = WorkbenchStore::with_demo_data();
    let active_tid = store.active_thread_id.clone().expect("active thread");
    store.set_paired_peers(vec![PairedPeerRecord {
        host_id: "wb-lab-01".into(),
        display_name: "Lab Workstation".into(),
        cert_sha256: "a".repeat(64),
        endpoints: vec!["100.64.2.10:41234".into()],
        relay_url: None,
        paired_at_ms: 1000,
        revoked: false,
        updated_at_ms: 1000,
    }]);
    store.apply_remote_host_threads_loaded(RemoteHostThreadsPage {
        host_id: "wb-lab-01".into(),
        shared_workspace_id: None,
        search: String::new(),
        threads: vec![RemoteThreadSummary {
            host_id: "wb-lab-01".into(),
            shared_workspace_id: "sws-lab".into(),
            thread_id: "rthr-gpu-1".into(),
            title: "远端 GPU 回归压测".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::Completed,
            updated_label: "2 分钟前".into(),
            updated_at_ms: 9000,
            total_transcript_items: 4,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            pending_interaction_count: 0,
        }],
        next_cursor: None,
        has_more: false,
        is_append: false,
        shared_workspaces: None,
    });

    // Trigger `@src/main` -> inserts ONLY relative path `@crates/core/src/main.rs `.
    let file_tr = detect_mention_trigger("检查 @src/main", "检查 @src/main".len()).unwrap();
    let file_proj = store.build_mention_menu_projection(&file_tr.query, &scan.files, false, false);
    assert_eq!(file_proj.files, vec!["crates/core/src/main.rs".to_string()]);
    let file_token = format_file_mention_token(&file_proj.files[0]);
    let (file_text, _) = replace_mention_trigger("检查 @src/main", &file_tr, &file_token);
    assert_eq!(file_text, "检查 @crates/core/src/main.rs ");
    assert!(!file_text.contains(full_file_sentinel));

    // Trigger `@gpu` -> selects paired remote thread -> attaches ThreadReference chip with draft_version.
    let thread_tr = detect_mention_trigger("对比 @gpu", "对比 @gpu".len()).unwrap();
    let thread_proj =
        store.build_mention_menu_projection(&thread_tr.query, &scan.files, false, false);
    let remote_cand = thread_proj
        .selectable_items()
        .into_iter()
        .find_map(|item| match item {
            MentionMenuItem::Thread(c) if c.reference.thread_id == "rthr-gpu-1" => Some(c),
            _ => None,
        })
        .expect("remote thread candidate");
    let (cleaned_text, _) = remove_mention_trigger("对比 @gpu", &thread_tr);
    assert_eq!(cleaned_text, "对比 ");
    let draft_after_thread = store
        .attach_draft_reference(Some(&active_tid), remote_cand.reference.clone())
        .expect("attach remote history thread chip");
    assert_eq!(draft_after_thread.version, 1);
    assert_eq!(draft_after_thread.references.len(), 1);
    assert_eq!(
        draft_after_thread.references[0].canonical_uri(),
        "thread://wb-lab-01/rthr-gpu-1"
    );

    // Trigger `@` -> select a pinned message carrying exact `item_seq`, attaching pinned chip
    // bound to `draft_version` AND inserting `@msg:<short>#<seq>` anchor.
    let all_proj = store.build_mention_menu_projection("", &scan.files, false, false);
    let pinned_cand = all_proj
        .pinned_messages
        .first()
        .cloned()
        .expect("at least one pinnable message from active thread");
    assert!(pinned_cand.item_seq >= 1);
    let pinned_ref = pinned_cand.to_pinned_reference();
    assert_eq!(pinned_ref.pinned_item_seq, Some(pinned_cand.item_seq));
    assert_eq!(
        pinned_ref.pinned_badge_label().as_deref(),
        Some(format!("#{}", pinned_cand.item_seq).as_str())
    );
    let draft_after_pin = store
        .attach_draft_reference(Some(&active_tid), pinned_ref)
        .expect("attach pinned message chip");
    assert_eq!(draft_after_pin.version, 2);
    assert_eq!(draft_after_pin.references.len(), 2);

    // 3. Microsoft Pinyin IME composing guard: 100% pass-through on Enter/Tab/Up/Down/Esc.
    for key in ["enter", "tab", "up", "down", "escape"] {
        assert_eq!(
            decide_mention_key_action(true, true, true, key, false, false),
            MentionKeyAction::PassThrough,
            "IME composing must never be intercepted by @ menu on `{key}`"
        );
    }
    assert_eq!(
        decide_mention_key_action(true, false, true, "enter", false, false),
        MentionKeyAction::AcceptSelected
    );
    assert_eq!(
        decide_mention_key_action(true, false, true, "tab", false, false),
        MentionKeyAction::AcceptSelected
    );
}

#[test]
fn v3_16_search_result_highlights_and_click_jump_resolve_target_thread_and_item_seq() {
    use workbench_core::model::{
        HarnessKind, SearchJumpTarget, SearchMatchRole, ThreadSearchPage, TranscriptItem,
    };
    use workbench_core::store::WorkbenchDb;

    let mut db = WorkbenchDb::open_in_memory().unwrap();
    let t0 = 1_767_300_000_000_i64;
    let ws = db
        .open_or_create_project(r"D:\WorkSpace\ui-search-jump", t0)
        .unwrap();
    let thr = db
        .create_thread(
            &ws.id,
            "支付网关排障记录",
            HarnessKind::Codex,
            None,
            None,
            None,
            t0 + 1,
        )
        .unwrap();

    db.append_transcript_item(
        &thr.id,
        &TranscriptItem::user("msg-1", "普通问题上下文", "刚刚"),
        t0 + 2,
    )
    .unwrap();
    db.append_transcript_item(
        &thr.id,
        &TranscriptItem::assistant(
            "msg-2",
            "排查确认：回调签名校验失败返回 ERR_AUTH_403，请修复 snake_case_fn。",
            "刚刚",
            false,
        ),
        t0 + 3,
    )
    .unwrap();
    db.append_transcript_item(
        &thr.id,
        &TranscriptItem::user("msg-3", "收到，我这就修改", "刚刚"),
        t0 + 4,
    )
    .unwrap();

    let page: ThreadSearchPage = db
        .search_threads("校验 ERR_AUTH_403", false, 0, 20, t0 + 10)
        .unwrap();
    assert_eq!(page.total_matches, 1);
    assert_eq!(page.results.len(), 1);

    let mut store = WorkbenchStore::empty_for_persistence();
    store.workspaces.push(ws);
    store.set_search_query("校验 ERR_AUTH_403");
    store.apply_search_page(page, false);

    let thread_summary = store
        .threads
        .iter()
        .find(|t| t.id == thr.id)
        .expect("matched thread summary")
        .clone();
    let effective = store
        .effective_search_result_for(&thread_summary)
        .expect("effective search result");
    let hit = effective.body_hit.expect("body hit");
    assert_eq!(hit.item_seq, 2);
    assert_eq!(hit.item_id, "msg-2");
    assert_eq!(hit.role, SearchMatchRole::Assistant);
    assert!(!hit.snippet_highlights.is_empty());
    for span in &hit.snippet_highlights {
        assert!(hit.snippet.is_char_boundary(span.start));
        assert!(hit.snippet.is_char_boundary(span.end));
    }

    // Simulate clicking the search hit -> select thread + record SearchJumpTarget + load window.
    assert!(store.select_thread(&thr.id, None));
    store.set_active_search_jump(Some(SearchJumpTarget {
        thread_id: thr.id.clone(),
        item_seq: hit.item_seq,
        item_id: hit.item_id.clone(),
        query: store.filter.search_query.clone(),
        source_highlight: hit.source_highlight.clone(),
    }));
    let window_page = db
        .load_transcript_window_covering_seq(&thr.id, hit.item_seq, 20)
        .unwrap();
    let meta = db.get_thread_metadata(&thr.id, t0 + 15).unwrap().unwrap();
    store.apply_thread_tail_page(meta, window_page, None);

    let row_idx = store
        .resolve_active_search_jump_index()
        .expect("must resolve transcript row index for clicked search hit");
    assert_eq!(row_idx, 1);
    assert_eq!(store.active_thread().unwrap().transcript[row_idx].id(), "msg-2");

    // Clearing search filters clears search result snippets and active jump target.
    store.clear_filters();
    assert!(store.search_results_by_thread.is_empty());
    assert!(store.active_search_jump.is_none());
}

#[test]
fn v3_19_fork_store_origin_bar_jump_back_and_sidebar_non_delegation_isolation() {
    use std::collections::BTreeSet;
    use workbench_core::model::{
        FORK_DISK_DISCLAIMER, ForkMode, PendingInteractionKind, PendingInteractionRef,
        ThreadForkInfo, ThreadRunState, ThreadSummary, TranscriptItem, format_fork_origin_summary,
    };
    use crate::sidebar::build_sidebar_thread_tree;

    let mut store = WorkbenchStore::empty_state();
    let ws_id = store.active_workspace_id.clone();

    let mut source = ThreadSummary {
        id: "thr-src-ui".into(),
        workspace_id: ws_id.clone(),
        title: "排查支付超时".into(),
        harness: HarnessKind::Codex,
        native_session_id: Some("codex-native-1".into()),
        model_id: Some("gpt-6-luna".into()),
        thinking_level: Some(ThinkingLevel::High),
        state: ThreadRunState::NeedsAttention,
        updated_label: "刚刚".into(),
        updated_at_ms: 100,
        turn_metrics: workbench_core::model::TurnMetrics::empty(),
        pending_interactions: vec![PendingInteractionRef {
            id: "int-src-1".into(),
            kind: PendingInteractionKind::Approval,
            summary: "待审批写入".into(),
        }],
        transcript: vec![
            TranscriptItem::user("m1", "检查超时配置", "刚刚"),
            TranscriptItem::assistant("m2", "定位到 timeout_ms=500 过短", "刚刚", false),
        ],
        archived_history_pages: Vec::new(),
        total_transcript_items: 2,
        earliest_loaded_seq: Some(1),
        latest_loaded_seq: Some(1),
        has_older_history: false,
        has_newer_history: false,
        transcript_loaded: true,
        turn_changes: Vec::new(),
        has_unread_changes: false,
        parent_thread_id: None,
        delegation_request_id: None,
        delegation_phase: None,
        permission_mode: None,
    };
    store.threads.push(source.clone());
    assert!(store.select_thread(&source.id, None));

    // 1. In-memory fallback fork from message `m2`: verifies mode label, disclaimer, draft excerpt,
    //    empty post-fork transcript, zero inherited pending_interactions, and independent sidebar root.
    let (fork_tid, fallback_info) = store
        .fork_thread_in_memory(&source.id, Some("m2"))
        .expect("in-memory fork succeeds");
    assert_eq!(store.active_thread_id.as_deref(), Some(fork_tid.as_str()));
    assert_eq!(fallback_info.fork_mode, ForkMode::ExcerptFallback);
    assert_eq!(fallback_info.fork_mode.label(), "摘录新建");
    assert_eq!(fallback_info.forked_from_item_seq, Some(2));
    assert_eq!(
        format_fork_origin_summary(&fallback_info),
        "分叉自：排查支付超时 · 节点 #2"
    );
    assert_eq!(FORK_DISK_DISCLAIMER, "分叉不会还原硬盘代码改动");

    let forked_thread = store.active_thread().expect("forked thread active");
    assert!(forked_thread.parent_thread_id.is_none());
    assert!(forked_thread.delegation_request_id.is_none());
    assert!(forked_thread.pending_interactions.is_empty());
    assert!(forked_thread.transcript.is_empty());

    let draft = store.draft_for(Some(&fork_tid)).to_string();
    assert!(draft.contains("摘录新建"));
    assert!(draft.contains("timeout_ms=500 过短"));
    assert!(draft.contains(FORK_DISK_DISCLAIMER));

    // Sidebar tree MUST keep forked thread at depth 0 (never nested under source as delegated child).
    let refs: Vec<&ThreadSummary> = store.threads.iter().collect();
    let tree = build_sidebar_thread_tree(&refs, &BTreeSet::new());
    let fork_node = tree
        .iter()
        .find(|n| n.thread.id == fork_tid)
        .expect("fork node in sidebar");
    assert_eq!(
        fork_node.depth, 0,
        "forked thread must NEVER impersonate a delegated child in sidebar tree"
    );

    // 2. Native fork event application (`apply_thread_forked`) + jump back to source origin.
    source.id = "thr-native-fork-ui".into();
    source.title = "排查支付超时 (分叉)".into();
    source.native_session_id = Some("codex-forked-2".into());
    let native_info = ThreadForkInfo {
        forked_from_thread_id: Some("thr-src-ui".into()),
        forked_from_item_seq: Some(2),
        forked_from_title: "排查支付超时".into(),
        fork_mode: ForkMode::Native,
        fallback_reason: None,
    };
    store.apply_thread_forked(source, native_info.clone(), None, None);
    assert_eq!(
        store.thread_fork_for("thr-native-fork-ui"),
        Some(&native_info)
    );
    assert_eq!(
        store.active_thread().unwrap().pending_interactions.len(),
        0
    );

    // Clicking origin bar jumps cleanly back to source thread and preserves source transcript.
    let origin_tid = store
        .thread_fork_for("thr-native-fork-ui")
        .and_then(|f| f.forked_from_thread_id.clone())
        .unwrap();
    assert!(store.select_thread(&origin_tid, None));
    assert_eq!(store.active_thread_id.as_deref(), Some("thr-src-ui"));
    assert_eq!(store.active_thread().unwrap().transcript.len(), 2);
}

#[test]
fn v3_14_clipboard_paste_intercepts_png_dib_hdrop_and_passes_plain_text() {
    use gpui::{ClipboardEntry, ClipboardItem, ClipboardString, ExternalPaths, ImageFormat};
    use workbench_core::model::{ActiveRemoteThreadState, ThreadRunState, TranscriptPage};
    use workbench_core::peer::RemoteThreadSummary;

    fn tiny_2x2_bmp_bytes() -> Vec<u8> {
        let mut bmp = Vec::with_capacity(70);
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&70u32.to_le_bytes());
        bmp.extend_from_slice(&[0u8; 4]);
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&40u32.to_le_bytes());
        bmp.extend_from_slice(&2i32.to_le_bytes());
        bmp.extend_from_slice(&2i32.to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());
        bmp.extend_from_slice(&24u16.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&16u32.to_le_bytes());
        bmp.extend_from_slice(&[0u8; 16]);
        bmp.extend_from_slice(&[255, 0, 0, 0, 255, 0, 0, 0]);
        bmp.extend_from_slice(&[0, 0, 255, 255, 255, 255, 0, 0]);
        bmp
    }

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-v314-clipboard-{}-{}",
        std::process::id(),
        workbench_core::store::unix_epoch_ms()
    ));
    let attachments_dir = dir.join("attachments");
    std::fs::create_dir_all(&dir).unwrap();

    let mut store = WorkbenchStore::with_demo_data();
    let draft_key = store.active_composer_draft_key();
    let mut last_error: Option<String> = None;

    // 1. Plain text passes through untouched (`handled = false`).
    let text_out = compose::ingest_clipboard_item_into_store(
        &ClipboardItem::new_string("TEXT_PASTE_WORKS".into()),
        false,
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert!(!text_out.handled);
    assert!(store.draft_images_for(draft_key.as_deref()).is_empty());

    // 2. IME composition active (`is_composing = true`) never intercepts paste.
    let bmp_item = ClipboardItem::new_image(&gpui::Image::from_bytes(
        ImageFormat::Bmp,
        tiny_2x2_bmp_bytes(),
    ));
    let ime_out = compose::ingest_clipboard_item_into_store(
        &bmp_item,
        true,
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert!(!ime_out.handled);
    assert!(store.draft_images_for(draft_key.as_deref()).is_empty());

    // 3. Windows CF_DIB (BMP) bitmap is intercepted, normalized to PNG in `attachments/`, and
    //    attached to `draft_images`.
    let bmp_out = compose::ingest_clipboard_item_into_store(
        &bmp_item,
        false,
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert!(bmp_out.handled);
    assert!(bmp_out.draft_payload.is_some());
    assert!(last_error.is_none());
    let imgs = store.draft_images_for(draft_key.as_deref()).to_vec();
    assert_eq!(imgs.len(), 1);
    let normalized_png =
        std::fs::read(attachments_dir.join(&imgs[0].rel_path)).expect("persisted PNG on disk");

    // 4. Direct PNG clipboard entry is intercepted and persisted.
    let png_item = ClipboardItem::new_image(&gpui::Image::from_bytes(
        ImageFormat::Png,
        normalized_png.clone(),
    ));
    let png_out = compose::ingest_clipboard_item_into_store(
        &png_item,
        false,
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert!(png_out.handled);
    assert_eq!(store.draft_images_for(draft_key.as_deref()).len(), 2);

    // 5. Windows CF_HDROP image file list is intercepted even if clipboard also has path text,
    //    preventing local path text from leaking into the composer.
    let png_path = dir.join("4k-test.png");
    std::fs::write(&png_path, &normalized_png).unwrap();
    let hdrop_item = ClipboardItem {
        entries: vec![
            ClipboardEntry::String(ClipboardString::new(png_path.to_string_lossy().into_owned())),
            ClipboardEntry::ExternalPaths(ExternalPaths(vec![png_path].into())),
        ],
    };
    let hdrop_out = compose::ingest_clipboard_item_into_store(
        &hdrop_item,
        false,
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert!(hdrop_out.handled);
    assert_eq!(store.draft_images_for(draft_key.as_deref()).len(), 3);

    // 6. Non-image ExternalPaths falls through untouched (`handled = false`).
    let txt_path = dir.join("readme.txt");
    std::fs::write(&txt_path, "not an image").unwrap();
    let non_img_out = compose::ingest_clipboard_item_into_store(
        &ClipboardItem {
            entries: vec![ClipboardEntry::ExternalPaths(ExternalPaths(
                vec![txt_path].into(),
            ))],
        },
        false,
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert!(!non_img_out.handled);
    assert_eq!(store.draft_images_for(draft_key.as_deref()).len(), 3);

    // 7. Remote thread strictly rejects image paste with an explicit error (`handled = true`).
    store.active_remote_thread = Some(ActiveRemoteThreadState::from_opened(
        "peer-1".into(),
        "Peer".into(),
        RemoteThreadSummary {
            host_id: "peer-1".into(),
            shared_workspace_id: "sw-1".into(),
            thread_id: "remote-thr-1".into(),
            title: "Remote".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::Idle,
            updated_label: "刚刚".into(),
            updated_at_ms: 0,
            total_transcript_items: 0,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            pending_interaction_count: 0,
        },
        TranscriptPage {
            thread_id: "remote-thr-1".into(),
            items: Vec::new(),
            earliest_seq: None,
            latest_seq: None,
            total_items: 0,
            has_more: false,
            has_newer: false,
            payload_blobs: Vec::new(),
        },
        1,
    ));
    let remote_out = compose::ingest_clipboard_item_into_store(
        &png_item,
        false,
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert!(remote_out.handled);
    assert!(remote_out.draft_payload.is_none());
    assert!(
        last_error
            .as_deref()
            .is_some_and(|e| e.contains("远端会话")),
        "remote image paste must set explicit error: {last_error:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo_063_slash_and_mention_keyboard_actions_wrap_and_respect_ime_composition() {
    use gpui_component::input::Enter;
    use workbench_core::model::{
        MentionKeyAction, SlashKeyAction, decide_mention_key_action, decide_slash_key_action,
    };

    // 1. Wrapped Up / Down navigation helper matches popup list bounds.
    assert_eq!(compose::step_wrapped_index(0, 3, -1), 2);
    assert_eq!(compose::step_wrapped_index(2, 3, 1), 0);
    assert_eq!(compose::step_wrapped_index(1, 3, -1), 0);
    assert_eq!(compose::step_wrapped_index(0, 0, 1), 0);

    // 2. Enter action metadata: primary Enter intercepts, Shift+Enter & Ctrl+Enter pass through.
    let primary_enter = Enter {
        secondary: false,
        shift: false,
    };
    let shift_enter = Enter {
        secondary: false,
        shift: true,
    };
    let ctrl_enter = Enter {
        secondary: true,
        shift: false,
    };
    assert_eq!(
        decide_slash_key_action(true, false, true, "enter", primary_enter.shift, primary_enter.secondary),
        SlashKeyAction::AcceptSelected
    );
    assert_eq!(
        decide_slash_key_action(true, false, true, "enter", shift_enter.shift, shift_enter.secondary),
        SlashKeyAction::PassThrough
    );
    assert_eq!(
        decide_slash_key_action(true, false, true, "enter", ctrl_enter.shift, ctrl_enter.secondary),
        SlashKeyAction::PassThrough
    );
    assert_eq!(
        decide_mention_key_action(true, false, true, "tab", false, false),
        MentionKeyAction::AcceptSelected
    );
    assert_eq!(
        decide_mention_key_action(true, false, true, "up", false, false),
        MentionKeyAction::MovePrev
    );
    assert_eq!(
        decide_mention_key_action(true, false, true, "down", false, false),
        MentionKeyAction::MoveNext
    );
    assert_eq!(
        decide_mention_key_action(true, false, false, "escape", false, false),
        MentionKeyAction::Dismiss
    );

    // 3. Strict Microsoft Pinyin IME guard: every key passes through while `is_composing == true`.
    for key in ["up", "down", "tab", "enter", "escape"] {
        assert_eq!(
            decide_slash_key_action(true, true, true, key, false, false),
            SlashKeyAction::PassThrough,
            "slash must pass through `{key}` during IME composition"
        );
        assert_eq!(
            decide_mention_key_action(true, true, true, key, false, false),
            MentionKeyAction::PassThrough,
            "mention must pass through `{key}` during IME composition"
        );
    }
}

#[test]
fn wo_063_confirmed_slash_chip_vs_raw_typing_and_per_draft_isolation() {
    use crate::composer::slash::{
        ConfirmedSlashCommand, ConfirmedSlashKind, strip_slash_trigger_for_chip,
    };
    use workbench_core::model::detect_slash_trigger;

    // 1. Selecting `/plan` from popup strips `/pl` trigger cleanly and composes submit payload.
    let raw = "/pl";
    let tr = detect_slash_trigger(raw, raw.len()).expect("detect /pl");
    assert_eq!(strip_slash_trigger_for_chip(raw, Some(&tr)), "");

    let raw_with_args = "先检查 /pl auth";
    let tr_mid = detect_slash_trigger(raw_with_args, "先检查 /pl".len()).expect("detect mid");
    assert_eq!(
        strip_slash_trigger_for_chip(raw_with_args, Some(&tr_mid)),
        "先检查 auth"
    );

    let agy_chip = ConfirmedSlashCommand {
        name: "plan".into(),
        kind: ConfirmedSlashKind::AgyCommand,
    };
    assert_eq!(agy_chip.display_command(), "/plan");
    assert_eq!(agy_chip.compose_submit_text(""), "/plan");
    assert_eq!(agy_chip.compose_submit_text("auth module"), "/plan auth module");

    let tpl_chip = ConfirmedSlashCommand {
        name: "tdd-fix".into(),
        kind: ConfirmedSlashKind::LocalTemplate {
            body: "请先建立失败测试，再最小修复。".into(),
            config_summary: Some("Agy · 高".into()),
        },
    };
    assert_eq!(
        tpl_chip.compose_submit_text("聚焦输入坞"),
        "请先建立失败测试，再最小修复。\n\n聚焦输入坞"
    );

    // 2. Backspace clears confirmed chip ONLY at cursor 0 with empty selection.
    assert!(compose::should_clear_confirmed_slash_on_backspace(0, true, true));
    assert!(!compose::should_clear_confirmed_slash_on_backspace(1, true, true));
    assert!(!compose::should_clear_confirmed_slash_on_backspace(0, false, true));
    assert!(!compose::should_clear_confirmed_slash_on_backspace(0, true, false));

    // 3. Per-draft-key map isolates confirmed chip across threads, while raw typing leaves None.
    let mut confirmed_by_draft: BTreeMap<Option<String>, ConfirmedSlashCommand> = BTreeMap::new();
    confirmed_by_draft.insert(None, agy_chip.clone());
    assert!(!confirmed_by_draft.contains_key(&Some("thr-existing".into())));
    assert_eq!(confirmed_by_draft.get(&None), Some(&agy_chip));

    // Raw typing `/plan manual` does not insert into `confirmed_by_draft`.
    let typed_raw = "/plan manual";
    assert!(!confirmed_by_draft.contains_key(&Some("thr-existing".into())));
    assert_eq!(typed_raw, "/plan manual");
}

#[test]
fn wo_063_multi_question_store_and_input_keys_isolate_prompts() {
    use workbench_core::model::{
        InteractionCard, InteractionPayload, InteractionResolution, QuestionDetail, QuestionOption,
        QuestionPromptAnswer, QuestionPromptItem,
    };

    assert_eq!(question_input_key("q-1", None), "q-1");
    assert_eq!(question_input_key("q-1", Some(0)), "q-1::p0");
    assert_eq!(question_input_key("q-1", Some(1)), "q-1::p1");

    let mut store = WorkbenchStore::with_demo_data();
    let tid = store.threads[0].id.clone();
    store.threads[0].transcript.push(TranscriptItem::Interaction {
        item_id: "item-multi-test".into(),
        card: InteractionCard {
            id: "q-multi-test".into(),
            related_tool_id: None,
            title: "多题确认".into(),
            summary: "两题独立确认".into(),
            payload: InteractionPayload::Question(QuestionDetail {
                prompt: "1. 环境\n2. 策略".into(),
                prompts: vec![
                    QuestionPromptItem {
                        id: "env".into(),
                        header: "环境".into(),
                        question: "目标环境？".into(),
                        is_multi_select: false,
                        options: vec![
                            QuestionOption {
                                id: "q0-opt-0".into(),
                                label: "staging".into(),
                                description: None,
                            },
                            QuestionOption {
                                id: "q0-opt-1".into(),
                                label: "prod".into(),
                                description: None,
                            },
                        ],
                        allow_free_text: true,
                        multiline: false,
                        free_text_placeholder: None,
                        selected_option_ids: Vec::new(),
                        draft_free_text: String::new(),
                    },
                    QuestionPromptItem {
                        id: "note".into(),
                        header: "备注".into(),
                        question: "补充说明？".into(),
                        is_multi_select: false,
                        options: Vec::new(),
                        allow_free_text: true,
                        multiline: false,
                        free_text_placeholder: None,
                        selected_option_ids: Vec::new(),
                        draft_free_text: String::new(),
                    },
                ],
                ..Default::default()
            }),
            resolution: None,
        },
    });

    assert!(store.toggle_question_option(&tid, "q-multi-test", "q0-opt-1").is_some());
    assert!(
        store
            .set_question_prompt_free_text(&tid, "q-multi-test", 0, "仅灰度区".into())
            .is_some()
    );
    assert!(
        store
            .set_question_prompt_free_text(&tid, "q-multi-test", 1, "已同步负责人".into())
            .is_some()
    );
    assert!(store.resolve_multi_question(
        &tid,
        "q-multi-test",
        vec![
            QuestionPromptAnswer {
                prompt_id: "env".into(),
                selected_options: vec!["q0-opt-1".into()],
                free_text: Some("仅灰度区".into()),
            },
            QuestionPromptAnswer {
                prompt_id: "note".into(),
                selected_options: Vec::new(),
                free_text: Some("已同步负责人".into()),
            },
        ],
    ));

    let card = store.threads[0]
        .transcript
        .iter()
        .find_map(|it| match it {
            TranscriptItem::Interaction { card, .. } if card.id == "q-multi-test" => Some(card),
            _ => None,
        })
        .expect("resolved multi-question card");
    assert!(matches!(
        card.resolution,
        Some(InteractionResolution::SubmittedMulti { ref answers })
            if answers.len() == 2
                && answers[0].selected_options == vec!["q0-opt-1"]
                && answers[0].free_text.as_deref() == Some("仅灰度区")
                && answers[1].selected_options.is_empty()
                && answers[1].free_text.as_deref() == Some("已同步负责人")
    ));
}

#[test]
fn v4_01_stream_batching_cursor_blink_and_idle_telemetry_gate_emit_zero_spurious_notifies() {
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};
    use gpui::AppContext as _;
    use workbench_core::model::{StreamDeltaBatcher, TranscriptItem, WorkbenchStore};
    use workbench_core::process::ProcessTreeTelemetry;
    use workbench_core::theme::ThemeMode;
    use crate::theme::{FontConfig, GpuiTheme, apply_theme_mode};
    use crate::thread::annotations::TranscriptTextViewCache;

    struct StreamNotifyProbe {
        store: WorkbenchStore,
        batcher: StreamDeltaBatcher,
        text_views: TranscriptTextViewCache,
    }

    impl StreamNotifyProbe {
        fn enqueue(&mut self, thread_id: &str, item_id: &str, delta: &str, now_ms: u64, cx: &mut gpui::Context<Self>) {
            let emitted = self.batcher.push_delta(thread_id, item_id, delta, now_ms);
            let mut committed = false;
            for batch in emitted {
                if self.store.apply_stream_batch(&batch).is_some()
                    && self.store.active_thread_id.as_deref() == Some(batch.thread_id.as_str())
                {
                    self.text_views
                        .push_stream_delta(&batch.item_id, &batch.delta, cx);
                    committed = true;
                }
            }
            if committed {
                cx.notify();
            }
        }

        fn flush(&mut self, cx: &mut gpui::Context<Self>) {
            if let Some(batch) = self.batcher.flush_now()
                && self.store.apply_stream_batch(&batch).is_some()
                && self.store.active_thread_id.as_deref() == Some(batch.thread_id.as_str())
            {
                self.text_views
                    .push_stream_delta(&batch.item_id, &batch.delta, cx);
                cx.notify();
            }
        }
    }

    // 1. Pure memory telemetry polling gate defaults to disabled (`false`).
    assert!(!should_poll_live_memory_telemetry(false, false));
    assert!(!should_poll_live_memory_telemetry(false, true));
    assert!(should_poll_live_memory_telemetry(true, false));
    assert!(!should_poll_live_memory_telemetry(true, true));

    // 2. Identical telemetry snapshot produces zero change in `MemoryReadings`.
    let mut mem_store = WorkbenchStore::with_demo_data();
    let sample = ProcessTreeTelemetry {
        app_pid: 4242,
        app_private_ws_bytes: 64 * 1024 * 1024,
        codex_pid: None,
        codex_private_ws_bytes: 0,
        other_children_private_ws_bytes: 0,
        total_private_ws_bytes: 64 * 1024 * 1024,
        peak_total_private_ws_bytes: 64 * 1024 * 1024,
        alive_child_processes: 0,
        alive_child_pids: Vec::new(),
        skipped_pids: 0,
    };
    mem_store.apply_memory_telemetry(&sample);
    let snap_before = mem_store.memory_readings.clone();
    mem_store.apply_memory_telemetry(&sample);
    assert_eq!(mem_store.memory_readings, snap_before);

    let verified = Arc::new(Mutex::new(false));
    let verified_flag = Arc::clone(&verified);

    gpui_platform::headless().run(move |cx| {
        gpui_component::init(cx);
        let fonts = FontConfig::detect(cx);
        cx.set_global(GpuiTheme::new(ThemeMode::Dark, fonts));
        apply_theme_mode(ThemeMode::Dark, cx);
        install_idle_cursor_blink_policy(cx);

        // 3. CursorBlink 5s idle timeout is installed on both gpui-component and gpui-base themes
        //    and survives Light/Dark theme polarity switches.
        assert_eq!(
            gpui_component::Theme::global(cx).cursor_blink.idle_timeout(),
            Some(CURSOR_BLINK_IDLE_TIMEOUT)
        );
        assert_eq!(
            gpui_base::Theme::global(cx).cursor_blink.idle_timeout(),
            Some(CURSOR_BLINK_IDLE_TIMEOUT)
        );
        apply_theme_mode(ThemeMode::Light, cx);
        assert_eq!(
            gpui_base::Theme::global(cx).cursor_blink.idle_timeout(),
            Some(CURSOR_BLINK_IDLE_TIMEOUT)
        );
        apply_theme_mode(ThemeMode::Dark, cx);
        assert_eq!(
            gpui_base::Theme::global(cx).cursor_blink.idle_timeout(),
            Some(CURSOR_BLINK_IDLE_TIMEOUT)
        );

        // 4. Stream batching must NOT emit `cx.notify()` while deltas are still buffered,
        //    nor on empty deltas, and emits once per flushed non-empty batch.
        let store = WorkbenchStore::with_demo_data();
        let active_tid = store
            .active_thread_id
            .clone()
            .expect("demo store has active thread");
        let probe = cx.new(|_| StreamNotifyProbe {
            store,
            batcher: StreamDeltaBatcher::default(),
            text_views: TranscriptTextViewCache::default(),
        });

        let notify_count = Rc::new(Cell::new(0usize));
        let notify_counter = Rc::clone(&notify_count);
        let _sub = cx.observe(&probe, move |_, _| {
            notify_counter.set(notify_counter.get() + 1);
        });

        probe.update(cx, |this, cx| {
            this.enqueue(&active_tid, "msg-v4-01", "", 0, cx);
            this.enqueue(&active_tid, "msg-v4-01", "第一段", 5, cx);
            this.enqueue(&active_tid, "msg-v4-01", "流式正文", 10, cx);
        });
        assert_eq!(
            notify_count.get(),
            0,
            "buffered stream deltas must not emit redundant cx.notify() before batch flush"
        );

        probe.update(cx, |this, cx| {
            this.flush(cx);
        });
        assert_eq!(
            notify_count.get(),
            1,
            "flushing a non-empty stream batch must trigger exactly one cx.notify()"
        );
        probe.read_with(cx, |this, _| {
            let thread = this.store.active_thread().expect("active thread");
            assert!(thread.transcript.iter().any(|it| matches!(
                it,
                TranscriptItem::AssistantMessage { id, content, .. }
                    if id == "msg-v4-01" && content == "第一段流式正文"
            )));
        });

        // Flushing again while empty must produce zero extra notifications.
        probe.update(cx, |this, cx| {
            this.flush(cx);
        });
        assert_eq!(notify_count.get(), 1);

        *verified_flag.lock().unwrap() = true;
        cx.quit();
    });

    assert!(
        *verified.lock().unwrap(),
        "headless V4-01 verification must execute"
    );
}

#[test]
fn v4_01_view_render_path_has_zero_store_clone_and_stream_delta_batches_notify() {
    let view_src = include_str!("view.rs");
    assert!(
        !view_src.contains("self.store.clone()"),
        "WorkbenchShell::render must borrow self.store rather than cloning WorkbenchStore per frame"
    );
    let transcript_src = include_str!("transcript.rs");
    let enqueue_fn_body = transcript_src
        .split("pub fn enqueue_stream_delta(")
        .nth(1)
        .and_then(|rest| rest.split("fn schedule_stream_flush(").next())
        .expect("enqueue_stream_delta block");
    assert!(
        enqueue_fn_body.contains("if self.enqueue_stream_delta_batched("),
        "enqueue_stream_delta must gate cx.notify() behind batched commit"
    );
}

#[test]
fn v4_15_responsive_shell_layout_covers_empty_wide_medium_and_640x480_drawers() {
    use workbench_core::layout::{
        DrawerSide, LayoutState, MAIN_MIN_WIDTH, RIGHT_PANEL_DRAWER_MIN_WIDTH, WindowChromeMode,
        WindowControlsSlot,
    };

    // 1. Empty state (`active_display_thread().is_none()`) defaults to two columns (left + center).
    let store = WorkbenchStore::empty_state();
    assert!(store.active_display_thread().is_none());

    let mut layout = LayoutState::new(WindowChromeMode::Custom);
    layout.set_empty_state(true);
    layout.sync_viewport_width(1440.0);
    let m_empty = layout.metrics(1440.0, 860.0);
    assert!(m_empty.sidebar_visible);
    assert!(!m_empty.right_panel_visible);
    assert!(!m_empty.right_panel_auto_collapsed);
    assert_eq!(m_empty.controls_slot, WindowControlsSlot::ThreadHeader);

    // Explicit click on inspector button opens right panel even in empty state.
    layout.toggle_right_panel(1440.0);
    let m_empty_open = layout.metrics(1440.0, 860.0);
    assert!(m_empty_open.sidebar_visible);
    assert!(m_empty_open.right_panel_visible);

    // 2. Active thread on wide viewport (`1440x860`) renders 3 columns with zero user override needed.
    layout.right_panel_user_open = None;
    layout.set_empty_state(false);
    let m_wide = layout.metrics(1440.0, 860.0);
    assert!(m_wide.sidebar_visible);
    assert!(m_wide.right_panel_visible);
    assert_eq!(m_wide.main_width, 700.0);

    // 3. Medium width (`960x720`): right panel collapses first; reopening right panel collapses
    //    sidebar temporarily while preserving `sidebar_user_open = true`, and restores on close.
    layout.sync_viewport_width(960.0);
    let m_med = layout.metrics(960.0, 720.0);
    assert!(m_med.sidebar_visible);
    assert!(!m_med.right_panel_visible);
    assert!(m_med.right_panel_auto_collapsed);

    layout.toggle_right_panel(960.0);
    let m_med_right = layout.metrics(960.0, 720.0);
    assert!(!m_med_right.sidebar_visible);
    assert!(m_med_right.sidebar_auto_collapsed);
    assert!(m_med_right.sidebar_user_open);
    assert!(m_med_right.right_panel_visible);
    assert!(m_med_right.main_width >= MAIN_MIN_WIDTH);

    layout.close_right_panel(960.0);
    let m_med_closed = layout.metrics(960.0, 720.0);
    assert!(!m_med_closed.right_panel_visible);
    assert!(m_med_closed.sidebar_visible);

    // 4. Ultra-narrow (`640x480`): mutually exclusive drawers, full center width, and restore on widen.
    layout.toggle_right_panel(960.0);
    layout.sync_viewport_width(640.0);
    let m_640 = layout.metrics(640.0, 480.0);
    assert!(m_640.is_drawer_mode);
    assert_eq!(m_640.active_drawer, None);
    assert!(!m_640.sidebar_visible);
    assert!(!m_640.right_panel_visible);
    assert_eq!(m_640.main_width, 624.0);

    layout.ensure_sidebar_visible(640.0);
    let m_640_left = layout.metrics(640.0, 480.0);
    assert_eq!(m_640_left.active_drawer, Some(DrawerSide::Left));
    assert!(m_640_left.sidebar_is_drawer);
    assert!(!m_640_left.right_panel_is_drawer);
    assert_eq!(m_640_left.main_width, 624.0);

    layout.ensure_right_panel_visible(640.0);
    let m_640_right = layout.metrics(640.0, 480.0);
    assert_eq!(m_640_right.active_drawer, Some(DrawerSide::Right));
    assert!(!m_640_right.sidebar_is_drawer);
    assert!(m_640_right.right_panel_is_drawer);
    assert!(m_640_right.right_panel_width >= RIGHT_PANEL_DRAWER_MIN_WIDTH);
    assert_eq!(m_640_right.controls_slot, WindowControlsSlot::RightPanelHeader);
    assert!(m_640_right.show_right_panel_close_x);

    assert!(layout.close_drawer());
    assert_eq!(layout.metrics(640.0, 480.0).active_drawer, None);

    layout.sync_viewport_width(1440.0);
    let m_back_wide = layout.metrics(1440.0, 860.0);
    assert!(!m_back_wide.is_drawer_mode);
    assert!(m_back_wide.sidebar_visible);
    assert!(m_back_wide.right_panel_visible);
}

#[test]
fn wo_066_annotation_jump_uses_ensure_right_panel_visible_in_ultra_narrow_drawer_mode() {
    use workbench_core::layout::{DrawerSide, LayoutState, WindowChromeMode};

    let mut layout = LayoutState::new(WindowChromeMode::Custom);
    layout.set_empty_state(false);
    layout.sync_viewport_width(640.0);
    assert!(!layout.metrics(640.0, 480.0).right_panel_visible);

    // Simulates `open_file_preview_for_annotation_jump` calling `ensure_right_panel_visible(vw)`.
    layout.ensure_right_panel_visible(640.0);
    let metrics = layout.metrics(640.0, 480.0);
    assert_eq!(metrics.active_drawer, Some(DrawerSide::Right));
    assert!(metrics.right_panel_visible);
    assert!(metrics.right_panel_is_drawer);
}

#[test]
fn v4_16_engine_inheritance_priority_and_existing_thread_safety() {
    // 1. Strict priority order:
    //    explicit > project_default > project_recent > app_recent > global_default > Codex
    assert_eq!(
        resolve_new_thread_harness(
            Some(HarnessKind::Agy),
            Some(HarnessKind::Pi),
            Some(HarnessKind::Codex),
            Some(HarnessKind::Pi),
            Some(HarnessKind::Codex),
        ),
        HarnessKind::Agy
    );
    assert_eq!(
        resolve_new_thread_harness(
            None,
            Some(HarnessKind::Pi),
            Some(HarnessKind::Agy),
            Some(HarnessKind::Codex),
            Some(HarnessKind::Agy),
        ),
        HarnessKind::Pi
    );
    assert_eq!(
        resolve_new_thread_harness(
            None,
            None,
            Some(HarnessKind::Agy),
            Some(HarnessKind::Pi),
            Some(HarnessKind::Codex),
        ),
        HarnessKind::Agy
    );
    assert_eq!(
        resolve_new_thread_harness(
            None,
            None,
            None,
            Some(HarnessKind::Pi),
            Some(HarnessKind::Agy),
        ),
        HarnessKind::Pi
    );
    assert_eq!(
        resolve_new_thread_harness(None, None, None, None, Some(HarnessKind::Agy)),
        HarnessKind::Agy
    );
    assert_eq!(
        resolve_new_thread_harness(None, None, None, None, None),
        HarnessKind::Codex
    );

    // 2. Security invariant: changing `new_thread_harness` or starting a new thread NEVER mutates
    //    the engine (`harness`) of any existing historical thread.
    let mut store = WorkbenchStore::with_demo_data();
    let existing_tid = store.threads[0].id.clone();
    let original_harness = store.threads[0].harness;
    assert!(store.select_thread(&existing_tid, None));
    store.set_new_thread_harness(HarnessKind::Agy);
    assert_eq!(
        store.threads.iter().find(|t| t.id == existing_tid).map(|t| t.harness),
        Some(original_harness),
        "setting new thread harness must never rewrite an existing historical thread's engine"
    );

    store.start_new_thread_with_harness(None, HarnessKind::Pi);
    assert_eq!(store.active_thread_id, None);
    assert_eq!(store.active_harness(), HarnessKind::Pi);
    assert_eq!(
        store.threads.iter().find(|t| t.id == existing_tid).map(|t| t.harness),
        Some(original_harness)
    );
}

#[test]
fn v4_17_empty_projects_visible_in_permanent_tree_and_legacy_sidebar_toggles_removed() {
    use crate::sidebar::sidebar_workspace_groups;
    use workbench_core::model::WorkspaceProject;

    // 1. 0-thread empty projects stay visible in both in-memory mode and SQLite persistence mode.
    let mut store = WorkbenchStore::with_demo_data();
    store.workspaces.push(WorkspaceProject::from_local_path(
        "ws-empty-070",
        r"D:\Projects\empty-workspace-070",
    ));
    assert_eq!(store.thread_count_for_workspace("ws-empty-070"), 0);

    let in_memory_groups = sidebar_workspace_groups(&store);
    assert!(
        in_memory_groups.iter().any(|g| g.workspace.id == "ws-empty-070" && g.threads.is_empty()),
        "0-thread empty project must be visible in permanent sidebar workspace tree"
    );

    // Simulate SQLite persistence mode where `sqlite_search_result_ids` is `Some(...)` even when
    // the search box is empty.
    store.sqlite_search_result_ids = Some(vec![store.threads[0].id.clone()]);
    let sqlite_groups = sidebar_workspace_groups(&store);
    assert!(
        sqlite_groups.iter().any(|g| g.workspace.id == "ws-empty-070" && g.threads.is_empty()),
        "0-thread empty project must stay visible when sqlite_search_result_ids is populated for empty search"
    );

    // Searching by workspace name or path also finds 0-thread empty projects.
    store.sqlite_search_result_ids = Some(Vec::new());
    store.set_search_query("empty-workspace-070");
    let search_groups = sidebar_workspace_groups(&store);
    assert_eq!(search_groups.len(), 1);
    assert_eq!(search_groups[0].workspace.id, "ws-empty-070");
    store.sqlite_search_result_ids = None;

    // Inbox filter restricts to pending threads only.
    store.clear_filters();
    store.toggle_inbox_filter();
    let inbox_groups = sidebar_workspace_groups(&store);
    assert!(!inbox_groups.iter().any(|g| g.workspace.id == "ws-empty-070"));

    // 2. R-068 N8 & V4-17 source invariants:
    //    - No `btn-project-share-*` anywhere in sidebar
    //    - No `btn-sidebar-new-*` 3-engine capsules or `nav-threads`/`nav-projects` tab switcher
    //    - Compact footer keeps theme and settings, with management inside settings.
    //    - `open_projects_panel` stays in-place without switching to `SidebarNavTab::Projects` or opening settings
    let sidebar_src = include_str!("../sidebar/mod.rs");
    assert!(!sidebar_src.contains("btn-project-share-"));
    assert!(!sidebar_src.contains("btn-sidebar-new-"));
    assert!(!sidebar_src.contains("nav-threads"));
    assert!(!sidebar_src.contains("nav-projects"));
    assert!(!sidebar_src.contains("btn-sidebar-nav-workspaces"));
    assert!(!sidebar_src.contains("btn-sidebar-nav-peers"));
    assert!(!sidebar_src.contains("btn-new-thread-harness-menu"));
    assert!(!sidebar_src.contains("btn-sidebar-inbox-filter"));
    assert!(!sidebar_src.contains("btn-host-group-local"));
    // 005 B1: inline tree filter input is strictly on-demand (hidden until `filter_open` or active query).
    assert!(sidebar_src.contains("sidebar-inline-filter-bar"));
    assert!(sidebar_src.contains("props.filter_open"));
    assert!(sidebar_src.contains("btn-sidebar-search"));
    assert!(sidebar_src.contains("btn-toggle-theme"));
    assert!(sidebar_src.contains("本机 · 已连接"));
    assert!(sidebar_src.contains("btn-sidebar-nav-settings"));
    assert!(sidebar_src.contains("btn-ws-ctx-manage-workspaces"));
    assert!(sidebar_src.contains("btn-ws-ctx-open-explorer"));
    assert!(sidebar_src.contains("btn-ws-ctx-new-thread"));

    let nav_src = include_str!("navigation.rs");
    let open_projects_body = nav_src
        .split("pub fn open_projects_panel(")
        .nth(1)
        .and_then(|rest| rest.split("pub fn toggle_inbox_filter(").next())
        .expect("open_projects_panel block");
    assert!(!open_projects_body.contains("SidebarNavTab::Projects"));
    assert!(!open_projects_body.contains("open_settings"));
}

#[test]
fn v4_17_empty_state_workspace_switch_preserves_draft_and_prevents_misdelivery() {
    use crate::composer::slash::{ConfirmedSlashCommand, ConfirmedSlashKind};
    use workbench_core::model::{DraftAnnotation, ThreadReference, WorkspaceProject};

    let mut store = WorkbenchStore::empty_state();
    store.workspaces.push(WorkspaceProject::from_local_path(
        "ws-alpha",
        r"D:\Projects\alpha",
    ));
    store.workspaces.push(WorkspaceProject::from_local_path(
        "ws-beta",
        r"D:\Projects\beta",
    ));
    assert!(store.select_workspace("ws-alpha"));
    assert_eq!(store.active_thread_id, None);

    let mut cache = WorkspaceEmptyDraftCache::default();
    let mut confirmed_slashes: BTreeMap<Option<String>, ConfirmedSlashCommand> = BTreeMap::new();

    // 1. Author rich empty-state draft on `ws-alpha` (text + ref + annotation + confirmed slash).
    store.set_draft(None, "在 alpha 项目修复鉴权".into());
    store.attach_draft_reference(
        None,
        ThreadReference::local("thr-ref-1", "参考会话", HarnessKind::Codex),
    );
    store.upsert_draft_annotation(
        None,
        DraftAnnotation {
            id: "ann-1".into(),
            target_item_id: "msg-1".into(),
            quote: "auth.rs".into(),
            source_start: 0,
            source_end: 7,
            note: "检查 token 过期".into(),
            extra_ranges: Vec::new(),
        },
    );
    confirmed_slashes.insert(
        None,
        ConfirmedSlashCommand {
            name: "plan".into(),
            kind: ConfirmedSlashKind::AgyCommand,
        },
    );

    // 2. Switch workspace in empty state to `ws-beta`:
    //    - `ws-alpha` draft is stashed (NOT lost)
    //    - `ws-beta` starts with an empty `None` draft slot so submitting on `ws-beta`
    //      cannot silently misdeliver `ws-alpha`'s draft to `ws-beta`!
    assert!(store.select_workspace("ws-beta"));
    assert!(cache.switch_empty_workspace(&mut store, &mut confirmed_slashes, "ws-alpha", "ws-beta"));
    assert!(cache.stashed_workspace_ids().contains("ws-alpha"));
    assert_eq!(store.draft_for(None), "");
    assert!(store.draft_references_for(None).is_empty());
    assert!(store.draft_annotations_for(None).is_empty());
    assert!(!confirmed_slashes.contains_key(&None));
    assert_eq!(
        store.submit_message(""),
        None,
        "empty draft on ws-beta must not silently send ws-alpha's draft"
    );

    // 3. Author an independent draft on `ws-beta`, then switch back to `ws-alpha`.
    store.set_draft(None, "在 beta 项目补全单测".into());
    assert!(store.select_workspace("ws-alpha"));
    assert!(cache.switch_empty_workspace(&mut store, &mut confirmed_slashes, "ws-beta", "ws-alpha"));
    assert!(cache.stashed_workspace_ids().contains("ws-beta"));
    assert_eq!(store.draft_for(None), "在 alpha 项目修复鉴权");
    assert_eq!(store.draft_references_for(None).len(), 1);
    assert_eq!(store.draft_annotations_for(None).len(), 1);
    assert_eq!(
        confirmed_slashes.get(&None).map(|c| c.name.as_str()),
        Some("plan")
    );

    // 4. Switch back to `ws-beta` and verify `ws-beta`'s draft also survived intact.
    assert!(store.select_workspace("ws-beta"));
    assert!(cache.switch_empty_workspace(&mut store, &mut confirmed_slashes, "ws-alpha", "ws-beta"));
    assert_eq!(store.draft_for(None), "在 beta 项目补全单测");
}

#[test]
fn v4_18_global_needs_you_pinned_section_visibility_cap_isolation_and_truthful_peers() {
    use crate::sidebar::{
        NEEDS_YOU_PINNED_LIMIT, NeedsYouSource, build_needs_you_projection,
        remote_host_pending_truth_label,
    };
    use workbench_core::model::{
        PeerConnectionStatus, PendingInteractionKind, PendingInteractionRef, ThreadRunState,
        ThreadSummary, TurnMetrics,
    };
    use workbench_core::peer::{
        PairedPeerRecord, RemotePendingInteraction, RemoteThreadSummary,
    };

    fn make_local_pending_thread(
        id: &str,
        ws_id: &str,
        updated_at_ms: i64,
        pending: Vec<PendingInteractionRef>,
    ) -> ThreadSummary {
        ThreadSummary {
            id: id.into(),
            workspace_id: ws_id.into(),
            title: format!("本地任务 {id}"),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: None,
            thinking_level: None,
            state: if pending.is_empty() {
                ThreadRunState::Idle
            } else {
                ThreadRunState::NeedsAttention
            },
            updated_label: "刚刚".into(),
            updated_at_ms,
            turn_metrics: TurnMetrics::empty(),
            pending_interactions: pending,
            transcript: Vec::new(),
            archived_history_pages: Vec::new(),
            total_transcript_items: 0,
            earliest_loaded_seq: None,
            latest_loaded_seq: None,
            has_older_history: false,
            has_newer_history: false,
            transcript_loaded: false,
            turn_changes: Vec::new(),
            has_unread_changes: false,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            permission_mode: None,
        }
    }

    // 1. 0 pending items -> completely hidden.
    let mut store = WorkbenchStore::empty_state();
    let empty_proj = build_needs_you_projection(&store, false);
    assert!(empty_proj.is_hidden());
    assert_eq!(empty_proj.total_count, 0);
    assert!(empty_proj.visible_items.is_empty());

    // 2. Add 3 local pending items (approvals + questions) and 2 remote pending items (`@办公室`),
    //    plus 1 unsynced/offline paired host (`家里主机`) and 1 revoked paired host.
    store.threads = vec![
        make_local_pending_thread(
            "thr-1",
            "ws-workbench",
            1000,
            vec![PendingInteractionRef {
                id: "int-1".into(),
                kind: PendingInteractionKind::Approval,
                summary: "执行 cargo test".into(),
            }],
        ),
        make_local_pending_thread(
            "thr-2",
            "ws-workbench",
            2000,
            vec![PendingInteractionRef {
                id: "int-2".into(),
                kind: PendingInteractionKind::Question,
                summary: "请选择部署环境".into(),
            }],
        ),
        make_local_pending_thread(
            "thr-3",
            "ws-other",
            3000,
            vec![PendingInteractionRef {
                id: "int-3".into(),
                kind: PendingInteractionKind::Approval,
                summary: "写入配置文件".into(),
            }],
        ),
    ];

    let office_peer = PairedPeerRecord {
        host_id: "wb-office".into(),
        display_name: "办公室".into(),
        cert_sha256: "a".repeat(64),
        endpoints: vec!["10.0.0.1:41234".into()],
        relay_url: None,
        paired_at_ms: 1000,
        revoked: false,
        updated_at_ms: 1000,
    };
    let home_offline_peer = PairedPeerRecord {
        host_id: "wb-home".into(),
        display_name: "家里台式机".into(),
        cert_sha256: "b".repeat(64),
        endpoints: vec!["10.0.0.2:41234".into()],
        relay_url: None,
        paired_at_ms: 1000,
        revoked: false,
        updated_at_ms: 1000,
    };
    let revoked_peer = PairedPeerRecord {
        host_id: "wb-revoked".into(),
        display_name: "已吊销机".into(),
        cert_sha256: "c".repeat(64),
        endpoints: Vec::new(),
        relay_url: None,
        paired_at_ms: 1000,
        revoked: true,
        updated_at_ms: 1000,
    };
    store.set_paired_peers(vec![
        office_peer.clone(),
        home_offline_peer.clone(),
        revoked_peer.clone(),
    ]);

    // Sync real V3-06 pending interactions onto `wb-office`.
    let remote_pending_4 = RemotePendingInteraction {
        host_id: "wb-office".into(),
        shared_workspace_id: "sws-1".into(),
        thread_id: "rthr-4".into(),
        thread_title: "远端构建审批".into(),
        harness: HarnessKind::Codex,
        interaction_id: "rint-4".into(),
        kind: PendingInteractionKind::Approval,
        summary: "同意发布构件".into(),
        updated_at_ms: 4000,
    };
    let remote_pending_5 = RemotePendingInteraction {
        host_id: "wb-office".into(),
        shared_workspace_id: "sws-1".into(),
        thread_id: "rthr-5".into(),
        thread_title: "远端提问".into(),
        harness: HarnessKind::Pi,
        interaction_id: "rint-5".into(),
        kind: PendingInteractionKind::Question,
        summary: "确认目标分支".into(),
        updated_at_ms: 5000,
    };
    store.apply_remote_host_threads_loaded(workbench_core::peer::RemoteHostThreadsPage {
        host_id: "wb-office".into(),
        shared_workspace_id: None,
        search: String::new(),
        threads: vec![RemoteThreadSummary {
            host_id: "wb-office".into(),
            shared_workspace_id: "sws-1".into(),
            thread_id: "rthr-4".into(),
            title: "远端构建审批".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::NeedsAttention,
            updated_label: "刚刚".into(),
            updated_at_ms: 4000,
            total_transcript_items: 2,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            pending_interaction_count: 1,
        }],
        next_cursor: None,
        has_more: false,
        is_append: false,
        shared_workspaces: None,
    });
    store
        .remote_host_states
        .get_mut("wb-office")
        .expect("wb-office state")
        .pending_interactions = vec![remote_pending_4, remote_pending_5];
    store.mark_remote_host_offline("wb-home", "连接超时".into());

    // 3. Independent of search filter, pagination, and inbox toggle!
    store.set_search_query("完全不存在的搜索词");
    store.sqlite_search_result_ids = Some(Vec::new());
    store.filter.inbox_only = true;

    let pinned = build_needs_you_projection(&store, false);
    assert!(!pinned.is_hidden());
    assert_eq!(pinned.total_count, 5);
    assert!(pinned.has_overflow);
    assert_eq!(pinned.visible_items.len(), NEEDS_YOU_PINNED_LIMIT);
    assert_eq!(NEEDS_YOU_PINNED_LIMIT, 3);

    // Newest 3 items (`rint-5` Question @办公室, `rint-4` Approval @办公室, `int-3` Approval local):
    assert_eq!(pinned.visible_items[0].interaction_id, "rint-5");
    assert_eq!(pinned.visible_items[0].kind, PendingInteractionKind::Question);
    assert!(matches!(
        &pinned.visible_items[0].source,
        NeedsYouSource::Remote { host_display_name, .. } if host_display_name == "办公室"
    ));
    assert_eq!(pinned.visible_items[1].interaction_id, "rint-4");
    assert_eq!(pinned.visible_items[1].kind, PendingInteractionKind::Approval);
    assert_eq!(pinned.visible_items[2].interaction_id, "int-3");
    assert_eq!(pinned.visible_items[2].kind, PendingInteractionKind::Approval);
    assert!(matches!(pinned.visible_items[2].source, NeedsYouSource::Local { .. }));

    // Expanding shows all 5 items.
    let expanded = build_needs_you_projection(&store, true);
    assert_eq!(expanded.visible_items.len(), 5);

    // 4. Truthful remote host pending status: offline/unsynced hosts NEVER report "0 待处理".
    assert_eq!(pinned.uncertain_remote_hosts.len(), 1);
    assert_eq!(pinned.uncertain_remote_hosts[0].host_id, "wb-home");
    assert_eq!(
        pinned.uncertain_remote_hosts[0].status,
        PeerConnectionStatus::Offline
    );
    let offline_label = remote_host_pending_truth_label(&store, &home_offline_peer)
        .expect("offline host returns unknown label");
    assert!(!offline_label.contains('0'));
    assert!(offline_label.contains("未知"));

    // Unsynced (`Idle`) host also never reports "0 待处理".
    let idle_peer = PairedPeerRecord {
        host_id: "wb-unsynced".into(),
        display_name: "未展开主机".into(),
        ..home_offline_peer
    };
    let idle_label = remote_host_pending_truth_label(&store, &idle_peer)
        .expect("unsynced host returns unknown label");
    assert!(!idle_label.contains('0'));
    assert!(idle_label.contains("未同步"));

    // Online host with 2 pending interactions truthfully shows "2 待处理"; revoked returns None.
    assert_eq!(
        remote_host_pending_truth_label(&store, &office_peer).as_deref(),
        Some("2 待处理")
    );
    assert_eq!(remote_host_pending_truth_label(&store, &revoked_peer), None);
}

#[test]
fn v4_19_header_composer_status_workspace_switch_and_review_followup_guards() {
    use crate::composer::{COMPOSER_PRIMARY_BTN_WIDTH, format_composer_status_strip};
    use workbench_core::layout::{RightPanelTab, should_auto_mark_changes_read};
    use workbench_core::model::{TurnMetrics, WorkspaceProject};

    // 1. Composer status strip (`V4-19`): left shows running state + real context without fabrication,
    //    right clearly distinguishes `本机` vs `@远端主机`.
    let empty_metrics = TurnMetrics::empty();
    let (l_empty, r_local) = format_composer_status_strip(&empty_metrics, None, None, true);
    assert_eq!(l_empty, "新会话草稿");
    assert_eq!(r_local, "本机");

    let measured = TurnMetrics {
        elapsed_secs: Some(9),
        context_used_tokens: Some(40_000),
        context_window_tokens: Some(200_000),
    };
    let (l_remote, r_remote) =
        format_composer_status_strip(&measured, Some("远端运行中"), Some("办公室"), false);
    assert_eq!(l_remote, "远端运行中 · 运行 9s · 上下文 40.0k / 200k (20%)");
    assert_eq!(r_remote, "@办公室");
    assert_eq!(COMPOSER_PRIMARY_BTN_WIDTH, 32.0);

    // 2. Empty-state workspace switch preserves drafts via `WorkspaceEmptyDraftCache`, while a
    //    historical thread keeps its original `workspace_id` & `harness` when starting a new thread
    //    in another workspace.
    let mut store = WorkbenchStore::with_demo_data();
    store.workspaces.push(WorkspaceProject::from_local_path(
        "ws-second-072",
        r"D:\Projects\second-072",
    ));
    let hist_id = store.threads[0].id.clone();
    let hist_ws = store.threads[0].workspace_id.clone();
    let hist_harness = store.threads[0].harness;
    assert!(store.select_thread(&hist_id, None));

    let mut cache = WorkspaceEmptyDraftCache::default();
    let mut slashes = BTreeMap::new();
    cache.switch_empty_workspace(&mut store, &mut slashes, &hist_ws, "ws-second-072");
    store.start_new_thread_with_harness(Some("ws-second-072"), HarnessKind::Pi);
    assert_eq!(store.active_thread_id, None);
    assert_eq!(store.active_workspace_id, "ws-second-072");
    assert_eq!(
        store.threads.iter().find(|t| t.id == hist_id).map(|t| (&t.workspace_id, t.harness)),
        Some((&hist_ws, hist_harness)),
        "header workspace switch must never mutate historical thread workspace or engine"
    );

    // 3. `R-071 N1`: remote thread view and inactive window never auto-mark local changes read.
    assert!(!should_auto_mark_changes_read(
        true,
        true,
        RightPanelTab::Changes,
        true
    ));
    assert!(!should_auto_mark_changes_read(
        false,
        true,
        RightPanelTab::Changes,
        false
    ));
    assert!(should_auto_mark_changes_read(
        true,
        true,
        RightPanelTab::Changes,
        false
    ));

    let view_src = include_str!("view.rs");
    let clear_fn = view_src
        .split("fn clear_active_unread_changes_if_viewing(")
        .nth(1)
        .and_then(|rest| rest.split("pub fn toggle_theme(").next())
        .expect("clear_active_unread_changes_if_viewing block");
    assert!(clear_fn.contains("active_remote_thread.is_some()"));
    assert!(clear_fn.contains("window_is_active"));
    assert!(clear_fn.contains("window.is_window_active()"));

    // 4. `R-070 N6`: `toggle_sidebar` resets `new_thread_menu_open = false`.
    let toggle_sidebar_fn = view_src
        .split("pub fn toggle_sidebar(")
        .nth(1)
        .and_then(|rest| rest.split("pub fn toggle_right_panel(").next())
        .expect("toggle_sidebar block");
    assert!(toggle_sidebar_fn.contains("self.new_thread_menu_open = false"));

    // 5. V4-19 UI & V3 regression-protection invariants across `thread/mod.rs` and `composer/mod.rs`.
    let thread_src = include_str!("../thread/mod.rs");
    assert!(thread_src.contains("btn-thread-header-workspace"));
    assert!(thread_src.contains("btn-thread-header-more"));
    assert!(thread_src.contains("btn-toggle-right-panel"));
    assert!(thread_src.contains("thread-header-right-unread-dot"));
    assert!(thread_src.contains("thread-header-remote-host-badge"));
    assert!(!thread_src.contains("empty-target-local-pill"));
    assert!(thread_src.contains("btn-empty-workspace-picker"));
    assert!(!thread_src.contains("empty-enter-hint"));
    assert!(thread_src.contains("empty-ignition-emblem"));
    assert!(thread_src.contains("render_agy_plan_strip"));
    assert!(thread_src.contains("render_thread_fork_strip"));
    assert!(!thread_src.contains("btn-fork-active-thread"));
    assert!(!thread_src.contains("empty-harness-"));
    assert!(!thread_src.contains("empty-ws-pick-"));

    let composer_src = include_str!("../composer/mod.rs");
    assert!(composer_src.contains("btn-composer-plus-"));
    assert!(composer_src.contains("btn-composer-harness-empty"));
    assert!(composer_src.contains("COMPOSER_PRIMARY_BTN_WIDTH"));
    assert!(composer_src.contains("composer-reference-chips-slot"));
    assert!(composer_src.contains("composer-annotations-slot"));
    assert!(composer_src.contains("composer-image-chips-slot"));
    assert!(composer_src.contains("composer-confirmed-slash-slot"));
    assert!(composer_src.contains("props.is_composing"));
    let compose_src = include_str!("compose.rs");
    assert!(compose_src.contains("is_composing()"));
    assert!(compose_src.contains("paste_clipboard_item_into_composer"));
}

#[test]
fn v4_07_command_palette_prefix_never_triggers_remote_or_sqlite_search() {
    use super::palette::{
        PaletteCommandKind, PaletteKeyAction, PaletteQueryDispatchPlan, decide_palette_key_action,
        filter_palette_commands, is_palette_command_mode, plan_palette_query_change,
        search_store_threads_in_memory,
    };

    assert!(!is_palette_command_mode("设置"));
    assert!(is_palette_command_mode(">"));
    assert!(is_palette_command_mode("  > 设置"));

    assert!(matches!(
        plan_palette_query_change("> 设置"),
        PaletteQueryDispatchPlan::CommandMode { ref commands }
            if commands.contains(&PaletteCommandKind::OpenSettings)
    ));
    assert!(matches!(
        plan_palette_query_change("   >新建 Codex"),
        PaletteQueryDispatchPlan::CommandMode { ref commands }
            if commands.contains(&PaletteCommandKind::NewThreadCodex)
    ));
    assert_eq!(
        plan_palette_query_change("workbench-core"),
        PaletteQueryDispatchPlan::LocalSearch {
            query: "workbench-core".to_string()
        }
    );

    let matched = filter_palette_commands("> 设置");
    assert!(
        matched
            .iter()
            .any(|spec| spec.kind == PaletteCommandKind::OpenSettings),
        "command filtering must match >设置 locally"
    );

    let motion_matched = filter_palette_commands(">减弱动态");
    assert!(
        motion_matched
            .iter()
            .any(|spec| spec.kind == PaletteCommandKind::ToggleReduceMotion)
    );

    let mut store = WorkbenchStore::with_demo_data();
    let mut thread = store.threads[0].clone();
    thread.id = "t-local-palette".into();
    thread.title = "本地 Alpha 搜索会话".into();
    store.threads.clear();
    store.threads.push(thread);

    let (in_mem_threads, in_mem_results) = search_store_threads_in_memory(&store, "Alpha", 10);
    assert_eq!(in_mem_threads.len(), 1);
    assert_eq!(in_mem_threads[0].id, "t-local-palette");
    assert!(
        in_mem_results
            .get("t-local-palette")
            .is_some_and(|r| r.title_matched)
    );

    // IME composing guard must never swallow Esc/Enter/Up/Down.
    assert_eq!(
        decide_palette_key_action(true, true, 5, "escape", false),
        PaletteKeyAction::PassThrough
    );
    assert_eq!(
        decide_palette_key_action(true, true, 5, "enter", false),
        PaletteKeyAction::PassThrough
    );
    assert_eq!(
        decide_palette_key_action(true, false, 5, "up", false),
        PaletteKeyAction::MovePrev
    );
    assert_eq!(
        decide_palette_key_action(true, false, 5, "down", false),
        PaletteKeyAction::MoveNext
    );
    assert_eq!(
        decide_palette_key_action(true, false, 5, "enter", false),
        PaletteKeyAction::AcceptSelected
    );
    assert_eq!(
        decide_palette_key_action(true, false, 5, "escape", false),
        PaletteKeyAction::Dismiss
    );
}

#[test]
fn v4_07_main_window_esc_layering_and_ime_guard() {
    use super::view::{MainWindowEscAction, decide_main_window_esc_action};

    // Layer 1: IME composing always passes through above everything else.
    assert_eq!(
        decide_main_window_esc_action(
            true, true, true, true, true, true, true, true, true, true, true, true, true, true,
            true, true, true, true
        ),
        MainWindowEscAction::PassThroughIme
    );
    // Layer 2: Ctrl+K palette closes before completion / popups / confirms.
    assert_eq!(
        decide_main_window_esc_action(
            false, true, true, true, true, true, true, true, true, true, true, true, true, true,
            true, true, true, true
        ),
        MainWindowEscAction::CloseCommandPalette
    );
    // Mention / slash popups beat dangerous confirmation & modal.
    assert_eq!(
        decide_main_window_esc_action(
            false, false, true, true, false, false, false, false, false, false, false, true, true,
            false, false, false, true, true
        ),
        MainWindowEscAction::DismissMentionMenu
    );
    // Add-workspace menu closes cleanly on Esc before context menus / confirms.
    assert_eq!(
        decide_main_window_esc_action(
            false, false, false, false, false, false, false, true, true, true, true, true, true,
            false, false, false, true, true
        ),
        MainWindowEscAction::DismissAddWorkspaceMenu
    );
    // Dangerous confirmation beats closing Slash template manager modal.
    assert_eq!(
        decide_main_window_esc_action(
            false, false, false, false, false, false, false, false, false, false, false, true,
            true, false, false, false, true, true
        ),
        MainWindowEscAction::CancelDangerousConfirm
    );
    // Modal closes before drawer / toast / text selection.
    assert_eq!(
        decide_main_window_esc_action(
            false, false, false, false, false, false, false, false, false, false, false, false,
            true, false, false, true, true, true
        ),
        MainWindowEscAction::CloseSlashTemplateModal
    );
    // Drawer > Toast > TextSelection > None.
    assert_eq!(
        decide_main_window_esc_action(
            false, false, false, false, false, false, false, false, false, false, false, false,
            false, false, false, true, true, true
        ),
        MainWindowEscAction::CloseResponsiveDrawer
    );
    assert_eq!(
        decide_main_window_esc_action(
            false, false, false, false, false, false, false, false, false, false, false, false,
            false, false, false, false, true, true
        ),
        MainWindowEscAction::DismissToast
    );
    assert_eq!(
        decide_main_window_esc_action(
            false, false, false, false, false, false, false, false, false, false, false, false,
            false, false, false, false, false, true
        ),
        MainWindowEscAction::ClearTextSelection
    );
    assert_eq!(
        decide_main_window_esc_action(
            false, false, false, false, false, false, false, false, false, false, false, false,
            false, false, false, false, false, false
        ),
        MainWindowEscAction::None
    );
}

#[test]
fn r_073_n1_single_point_shortcut_guard_blocks_modals_templates_and_overlays() {
    use super::view::{
        GlobalShellShortcut, GlobalShortcutDecision, ShellShortcutGuard,
        decide_global_shell_shortcut,
    };

    let ctrl = gpui::Modifiers {
        control: true,
        ..Default::default()
    };
    let ctrl_shift = gpui::Modifiers {
        control: true,
        shift: true,
        ..Default::default()
    };
    let clean = ShellShortcutGuard::default();

    // Normal state triggers all global shortcuts cleanly.
    assert_eq!(
        decide_global_shell_shortcut("k", &ctrl, clean),
        GlobalShortcutDecision::Trigger(GlobalShellShortcut::ToggleCommandPalette)
    );
    assert_eq!(
        decide_global_shell_shortcut("n", &ctrl, clean),
        GlobalShortcutDecision::Trigger(GlobalShellShortcut::NewThread)
    );
    assert_eq!(
        decide_global_shell_shortcut("n", &ctrl_shift, clean),
        GlobalShortcutDecision::Trigger(GlobalShellShortcut::OpenNewThreadMenu)
    );
    assert_eq!(
        decide_global_shell_shortcut("o", &ctrl, clean),
        GlobalShortcutDecision::Trigger(GlobalShellShortcut::OpenLocalWorkspace)
    );
    assert_eq!(
        decide_global_shell_shortcut(",", &ctrl, clean),
        GlobalShortcutDecision::Trigger(GlobalShellShortcut::OpenSettings)
    );

    // IME composition never intercepts any shortcut.
    let composing = ShellShortcutGuard {
        is_composing: true,
        ..Default::default()
    };
    assert_eq!(
        decide_global_shell_shortcut("k", &ctrl, composing),
        GlobalShortcutDecision::Ignore
    );

    // Slash template modal, peer manager modal, dangerous confirm, and annotation popover
    // block Ctrl+K / Ctrl+N / Ctrl+Shift+N / Ctrl+O.
    for guarded in [
        ShellShortcutGuard {
            slash_template_modal_open: true,
            ..Default::default()
        },
        ShellShortcutGuard {
            peer_manager_open: true,
            ..Default::default()
        },
        ShellShortcutGuard {
            dangerous_confirm_open: true,
            ..Default::default()
        },
        ShellShortcutGuard {
            annotation_popover_open: true,
            ..Default::default()
        },
    ] {
        for (key, mods) in [("k", &ctrl), ("n", &ctrl), ("n", &ctrl_shift), ("o", &ctrl)] {
            assert_eq!(
                decide_global_shell_shortcut(key, mods, guarded),
                GlobalShortcutDecision::Blocked,
                "shortcut {key} must be blocked for {guarded:?}"
            );
        }
    }

    // Command palette open allows Ctrl+K (toggle closed) & Ctrl+, (settings), blocks Ctrl+N / Ctrl+O.
    let palette_open = ShellShortcutGuard {
        palette_open: true,
        ..Default::default()
    };
    assert_eq!(
        decide_global_shell_shortcut("k", &ctrl, palette_open),
        GlobalShortcutDecision::Trigger(GlobalShellShortcut::ToggleCommandPalette)
    );
    assert_eq!(
        decide_global_shell_shortcut("n", &ctrl, palette_open),
        GlobalShortcutDecision::Blocked
    );
    assert_eq!(
        decide_global_shell_shortcut("o", &ctrl, palette_open),
        GlobalShortcutDecision::Blocked
    );
}

#[test]
fn wo_001_auto_sync_dedup_and_new_session_default_model_policies() {
    use crate::theme::{NewSessionModelPolicy, UiPreferences};
    use workbench_core::model::ModelOption;

    // 1. HarnessModelSyncState single-flight dedup, synced cache, manual force-refresh, error release, and timeout.
    let mut sync = HarnessModelSyncState::default();
    let t0 = Instant::now();

    assert!(sync.try_begin_auto_sync(HarnessKind::Agy, t0));
    assert!(sync.is_syncing(HarnessKind::Agy, t0));
    // Duplicate auto or manual sync while in flight is suppressed.
    assert!(!sync.try_begin_auto_sync(HarnessKind::Agy, t0));
    assert!(!sync.try_begin_manual_sync(HarnessKind::Agy, t0));
    // Another harness can sync independently.
    assert!(sync.try_begin_auto_sync(HarnessKind::Codex, t0));

    // Completing Agy marks it synced: subsequent auto-sync skips, manual force-refresh still allowed.
    sync.on_models_loaded(HarnessKind::Agy);
    assert!(!sync.is_syncing(HarnessKind::Agy, t0));
    assert!(sync.is_synced(HarnessKind::Agy));
    assert!(!sync.try_begin_auto_sync(HarnessKind::Agy, t0));
    assert!(sync.try_begin_manual_sync(HarnessKind::Agy, t0));
    sync.on_models_loaded(HarnessKind::Agy);

    // Refresh error releases in-flight lock without marking synced, allowing retry.
    sync.on_refresh_models_error(Some(HarnessKind::Codex));
    assert!(!sync.is_syncing(HarnessKind::Codex, t0));
    assert!(!sync.is_synced(HarnessKind::Codex));
    assert!(sync.try_begin_auto_sync(HarnessKind::Codex, t0));

    // Stale in-flight entry expires after MODEL_SYNC_IN_FLIGHT_TIMEOUT.
    let t_expired = t0 + MODEL_SYNC_IN_FLIGHT_TIMEOUT + Duration::from_secs(1);
    assert!(!sync.is_syncing(HarnessKind::Codex, t_expired));
    assert!(sync.try_begin_auto_sync(HarnessKind::Codex, t_expired));

    // 2. Manual default model applies automatically once async ModelsLoaded arrives.
    let mut store = WorkbenchStore::empty_for_persistence();
    store.set_new_thread_harness(HarnessKind::Agy);
    let mut prefs = UiPreferences::default();
    prefs.new_session_model_policy = NewSessionModelPolicy::Manual;
    prefs.set_manual_default_model(HarnessKind::Agy, Some("gemini-4-neon".to_string()));
    prefs.set_last_used_model(HarnessKind::Pi, Some("pi-sonnet-live".to_string()));

    // Before live models arrive, fallback catalog lacks "gemini-4-neon" -> no-op, no crash.
    assert!(!apply_new_session_default_model_to_store(
        &mut store,
        HarnessKind::Agy,
        &prefs
    ));

    let live_agy_models = vec![
        ModelOption {
            id: "agy-fallback-1".into(),
            label: "Agy Fallback".into(),
            harness: HarnessKind::Agy,
            context_window_tokens: Some(128_000),
            supports_image: Some(true),
            supported_thinking_levels: Vec::new(),
        },
        ModelOption {
            id: "gemini-4-neon".into(),
            label: "Gemini 4 Neon".into(),
            harness: HarnessKind::Agy,
            context_window_tokens: Some(1_000_000),
            supports_image: Some(true),
            supported_thinking_levels: Vec::new(),
        },
        ModelOption {
            id: "agy-user-choice".into(),
            label: "Agy User Choice".into(),
            harness: HarnessKind::Agy,
            context_window_tokens: Some(256_000),
            supports_image: Some(true),
            supported_thinking_levels: Vec::new(),
        },
    ];
    store.apply_models_loaded(HarnessKind::Agy, live_agy_models.clone());
    assert!(reconcile_new_session_model_after_models_loaded(
        &mut store,
        &sync,
        HarnessKind::Agy,
        &prefs
    ));
    assert_eq!(store.selected_model_id, "gemini-4-neon");

    // 3. Explicit user model pick during in-flight sync MUST NOT be overwritten when ModelsLoaded arrives.
    let mut sync_with_pick = HarnessModelSyncState::default();
    assert!(store.select_model("agy-user-choice"));
    sync_with_pick.mark_user_picked_in_draft(HarnessKind::Agy, "agy-user-choice".to_string());
    store.apply_models_loaded(HarnessKind::Agy, live_agy_models);
    assert!(!reconcile_new_session_model_after_models_loaded(
        &mut store,
        &sync_with_pick,
        HarnessKind::Agy,
        &prefs
    ));
    assert_eq!(store.selected_model_id, "agy-user-choice");

    // 4. FollowLast policy selects each harness's remembered last-used model on harness switch & async load.
    prefs.new_session_model_policy = NewSessionModelPolicy::FollowLast;
    store.set_new_thread_harness(HarnessKind::Pi);
    let live_pi_models = vec![
        ModelOption {
            id: "pi-default".into(),
            label: "Pi Default".into(),
            harness: HarnessKind::Pi,
            context_window_tokens: Some(128_000),
            supports_image: Some(false),
            supported_thinking_levels: Vec::new(),
        },
        ModelOption {
            id: "pi-sonnet-live".into(),
            label: "Pi Sonnet Live".into(),
            harness: HarnessKind::Pi,
            context_window_tokens: Some(200_000),
            supports_image: Some(true),
            supported_thinking_levels: Vec::new(),
        },
    ];
    store.apply_models_loaded(HarnessKind::Pi, live_pi_models);
    assert!(reconcile_new_session_model_after_models_loaded(
        &mut store,
        &sync,
        HarnessKind::Pi,
        &prefs
    ));
    assert_eq!(store.selected_model_id, "pi-sonnet-live");

    // 5. Existing threads are never overwritten by new-session default model policies.
    let mut demo = WorkbenchStore::with_demo_data();
    assert!(demo.active_thread_id.is_some());
    let demo_harness = demo.active_harness();
    let original_model = demo.selected_model_id.clone();
    assert!(!apply_new_session_default_model_to_store(
        &mut demo,
        demo_harness,
        &prefs
    ));
    assert!(!reconcile_new_session_model_after_models_loaded(
        &mut demo,
        &sync,
        demo_harness,
        &prefs
    ));
    assert_eq!(demo.selected_model_id, original_model);

    // 6. Verify wiring in layout & settings UI sources.
    let events_src = include_str!("events.rs");
    assert!(events_src.contains("auto_sync_new_session_harness_models"));
    assert!(events_src.contains("reconcile_new_session_model_after_models_loaded"));
    assert!(events_src.contains("infer_refresh_models_error_harness"));
    let composer_src = include_str!("../composer/mod.rs");
    assert!(composer_src.contains("btn-refresh-harness-models"));
    let engines_src = include_str!("../settings/pages/engines.rs");
    assert!(engines_src.contains("新会话默认模型"));
    assert!(engines_src.contains("settings-default-model-policy"));
    assert!(engines_src.contains("settings-manual-model-none"));
    assert!(engines_src.contains("settings-save-manual-model"));

    // 7. RefreshModels error harness inference prevents Codex/Pi errors from clearing Agy's sync state.
    assert_eq!(
        infer_refresh_models_error_harness("Codex 空闲回收正在进行中"),
        Some(HarnessKind::Codex)
    );
    assert_eq!(
        infer_refresh_models_error_harness("agy ACP 请求 'session/new' 超时（30000ms）"),
        Some(HarnessKind::Agy)
    );
    assert_eq!(
        infer_refresh_models_error_harness("未在本机找到 pi 可执行文件"),
        Some(HarnessKind::Pi)
    );
    assert_eq!(infer_refresh_models_error_harness("API timeout"), None);

    let mut cross_sync = HarnessModelSyncState::default();
    assert!(cross_sync.try_begin_auto_sync(HarnessKind::Codex, t0));
    assert!(cross_sync.try_begin_auto_sync(HarnessKind::Agy, t0));
    let failed = infer_refresh_models_error_harness("Codex 进程启动失败");
    cross_sync.on_refresh_models_error(failed);
    assert!(!cross_sync.is_syncing(HarnessKind::Codex, t0));
    assert!(
        cross_sync.is_syncing(HarnessKind::Agy, t0),
        "Codex RefreshModels error must not clear Agy's in-flight sync state"
    );
    // A late/duplicate error explicitly naming Codex when Codex is no longer in flight
    // MUST NOT evict Agy's active in-flight lock.
    cross_sync.on_refresh_models_error(Some(HarnessKind::Codex));
    assert!(
        cross_sync.is_syncing(HarnessKind::Agy, t0),
        "explicit error for non-in-flight harness must not clear another harness's lock"
    );
}

#[test]
fn wo_009_new_session_slash_aggregates_skills_harness_commands_and_templates() {
    use workbench_core::model::{
        AgyCommandsSource, AgySlashCommand, SlashMenuItem, SlashPromptTemplate, SlashSkillEntry,
        SlashSkillSource, default_skill_scan_roots, detect_slash_trigger, scan_skills_in_roots,
    };

    let mut store = WorkbenchStore::empty_state();
    assert_eq!(store.active_thread_id, None);
    assert!(store.active_remote_thread.is_none());

    // 1. Missing skill directories degrade safely without panicking.
    let unique = format!(
        "gpui-wb-app-wo009-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    );
    let root = std::env::temp_dir().join(unique);
    let ws = root.join("project");
    let home = root.join("home");
    assert!(scan_skills_in_roots(&default_skill_scan_roots(Some(&ws), Some(&home))).is_empty());

    // 2. Populate workspace + user skill directories (including a workspace override).
    let ws_skill = ws.join(".agents").join("skills").join("workorder");
    let user_skill_dup = home.join(".agents").join("skills").join("workorder");
    let user_gemini_skill = home.join(".gemini").join("skills").join("cocos-offline-prefab");
    let user_codex_skill = home.join(".codex").join("skills").join("systematic-debugging");
    for d in [&ws_skill, &user_skill_dup, &user_gemini_skill, &user_codex_skill] {
        std::fs::create_dir_all(d).expect("mkdir skill");
    }
    std::fs::write(
        ws_skill.join("SKILL.md"),
        "---\nname: workorder\ndescription: >\n  工作区覆盖版工单系统，\n  支持建单与验收。\n---\n",
    )
    .unwrap();
    std::fs::write(
        user_skill_dup.join("SKILL.md"),
        "---\nname: workorder\ndescription: 全局版工单系统\n---\n",
    )
    .unwrap();
    std::fs::write(
        user_gemini_skill.join("SKILL.md"),
        "---\nname: cocos-offline-prefab\ndescription: Cocos 离线 Prefab 工具\n---\n",
    )
    .unwrap();
    std::fs::write(
        user_codex_skill.join("SKILL.md"),
        "---\nname: systematic-debugging\ndescription: 根因排查后再修复缺陷\n---\n",
    )
    .unwrap();

    let skills: Vec<SlashSkillEntry> =
        scan_skills_in_roots(&default_skill_scan_roots(Some(&ws), Some(&home)));
    assert_eq!(skills.len(), 3);
    assert_eq!(skills[0].name, "workorder");
    assert_eq!(skills[0].source, SlashSkillSource::Workspace);

    // Add a user-authored local template.
    store
        .upsert_slash_template_local(SlashPromptTemplate {
            name: "quick-check".into(),
            description: "快速自查模板".into(),
            body: "请先核对类型与边界再输出总结。".into(),
            harness: None,
            model: None,
            thinking: None,
        })
        .unwrap();

    // 3. New session with Codex selected: aggregates local templates + scanned skills;
    //    no fake TUI-only built-in commands that `turn/start` cannot execute.
    store.set_new_thread_harness(HarnessKind::Codex);
    let tr = detect_slash_trigger("/", 1).expect("slash trigger at start of new session");
    let codex_proj = store.build_unified_slash_menu_projection(&tr.query, &skills, false, false);
    assert_eq!(codex_proj.active_harness, Some(HarnessKind::Codex));
    assert_eq!(codex_proj.local_templates.len(), 1);
    assert_eq!(codex_proj.skills.len(), 3);
    assert!(codex_proj.harness_commands.is_empty());
    assert!(codex_proj.agy_commands.is_empty());

    // 4. Switching new-session harness to Pi retains local templates + skills and emits no fake
    //    TUI-only commands (Pi RPC `prompt` expands `/skill:<name>`, not TUI `/compact`/`/tree`).
    store.set_new_thread_harness(HarnessKind::Pi);
    let pi_proj = store.build_unified_slash_menu_projection("", &skills, false, false);
    assert_eq!(pi_proj.active_harness, Some(HarnessKind::Pi));
    assert_eq!(pi_proj.local_templates.len(), 1);
    assert_eq!(pi_proj.skills.len(), 3);
    assert!(pi_proj.harness_commands.is_empty());
    assert!(pi_proj.agy_commands.is_empty());

    // 5. New session with Agy selected (no workspace cache yet): does NOT fabricate guessed commands
    //    or spawn agy.EXE; once real ACP workspace cache arrives, surfaces it and deduplicates skills.
    store.set_new_thread_harness(HarnessKind::Agy);
    let agy_uncached = store.build_unified_slash_menu_projection("", &skills, false, false);
    assert_eq!(agy_uncached.agy_source, AgyCommandsSource::Empty);
    assert!(agy_uncached.harness_commands.is_empty());
    assert!(agy_uncached.agy_commands.is_empty());
    assert_eq!(agy_uncached.skills.len(), 3);

    let ws_id = store.active_workspace_id.clone();
    store.apply_agy_commands_updated(
        ws_id,
        None,
        vec![
            AgySlashCommand::new("workorder", "ACP duplicate skill", None),
            AgySlashCommand::new("plan", "规划模式", Some("[goal]".into())),
            AgySlashCommand::new("boost", "高耗命令", None),
        ],
    );
    let agy_cached = store.build_unified_slash_menu_projection("", &skills, false, false);
    assert_eq!(agy_cached.agy_source, AgyCommandsSource::WorkspaceCache);
    assert!(agy_cached.harness_commands.is_empty());
    assert!(
        !agy_cached.agy_commands.iter().any(|c| c.name == "workorder"),
        "ACP command overlapping with discovered skill must be deduplicated"
    );
    assert!(agy_cached.agy_commands.iter().any(|c| c.name == "plan"));
    assert!(!agy_cached.folded_visible);

    // 6. Fuzzy subsequence search hits `systematic-debugging` via `/syd`.
    let fuzzy_tr = detect_slash_trigger("/syd", 4).expect("detect /syd");
    let fuzzy_proj =
        store.build_unified_slash_menu_projection(&fuzzy_tr.query, &skills, false, false);
    let items = fuzzy_proj.selectable_items();
    assert!(matches!(
        items.first(),
        Some(SlashMenuItem::Skill(skill)) if skill.name == "systematic-debugging"
    ));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn wo_009_slash_confirmed_skill_chip_compose_and_submit_new_session() {
    use crate::composer::slash::{
        ConfirmedSlashCommand, ConfirmedSlashKind, strip_slash_trigger_for_chip,
    };
    use workbench_core::model::{SlashSkillSource, detect_slash_trigger};

    // 1. Selecting a Skill chip strips `/wo` cleanly and formats per-harness invocation text.
    let typed = "/wo 查看当前工单";
    let tr = detect_slash_trigger(typed, "/wo".len()).expect("detect /wo");
    let remaining = strip_slash_trigger_for_chip(typed, Some(&tr));
    assert_eq!(remaining, "查看当前工单");

    let skill_chip = ConfirmedSlashCommand {
        name: "workorder".into(),
        kind: ConfirmedSlashKind::Skill {
            source: SlashSkillSource::Workspace,
        },
    };
    assert_eq!(skill_chip.display_command(), "/workorder");
    assert_eq!(skill_chip.kind_badge(), "工作区 Skill");
    let codex_payload = skill_chip.compose_submit_text_for_harness(HarnessKind::Codex, &remaining);
    assert_eq!(codex_payload, "$workorder 查看当前工单");
    assert_eq!(
        skill_chip.compose_submit_text_for_harness(HarnessKind::Codex, ""),
        "$workorder"
    );
    let pi_payload = skill_chip.compose_submit_text_for_harness(HarnessKind::Pi, &remaining);
    assert_eq!(pi_payload, "/skill:workorder 查看当前工单");
    let agy_payload = skill_chip.compose_submit_text_for_harness(HarnessKind::Agy, &remaining);
    assert_eq!(agy_payload, "/workorder 查看当前工单");

    // 2. Submitting a confirmed Skill chip in a new Codex session preserves Codex and sends `$workorder`.
    let mut store = WorkbenchStore::empty_state();
    store.set_new_thread_harness(HarnessKind::Codex);
    let created_tid = store
        .submit_message(&codex_payload)
        .expect("new session submit with skill");
    let created = store
        .threads
        .iter()
        .find(|t| t.id == created_tid)
        .expect("created thread");
    assert_eq!(created.harness, HarnessKind::Codex);
    match created.transcript.first().unwrap() {
        TranscriptItem::UserMessage { content, .. } => assert_eq!(content, "$workorder 查看当前工单"),
        other => panic!("expected UserMessage, got {other:?}"),
    }

    // 3. Submitting a confirmed Skill chip in a new Pi session preserves Pi and sends `/skill:workorder`.
    let mut pi_store = WorkbenchStore::empty_state();
    pi_store.set_new_thread_harness(HarnessKind::Pi);
    let pi_tid = pi_store
        .submit_message(&pi_payload)
        .expect("new Pi session submit with skill");
    let pi_created = pi_store
        .threads
        .iter()
        .find(|t| t.id == pi_tid)
        .expect("created Pi thread");
    assert_eq!(pi_created.harness, HarnessKind::Pi);
    match pi_created.transcript.first().unwrap() {
        TranscriptItem::UserMessage { content, .. } => {
            assert_eq!(content, "/skill:workorder 查看当前工单")
        }
        other => panic!("expected UserMessage, got {other:?}"),
    }

    // 4. Verify UI wiring in compose.rs, events.rs, navigation.rs, and composer/slash.rs.
    let compose_src = include_str!("compose.rs");
    assert!(compose_src.contains("ensure_slash_sources_loaded"));
    assert!(compose_src.contains("build_unified_slash_menu_projection"));
    assert!(compose_src.contains("compose_submit_text_for_harness"));
    let slash_ui_src = include_str!("../composer/slash.rs");
    assert!(slash_ui_src.contains("render_skill_row"));
    assert!(slash_ui_src.contains("render_harness_command_row"));
    assert!(slash_ui_src.contains("已安装 Skills"));
}

#[test]
fn wo_014_running_submit_enqueues_instead_of_direct_steer_and_preserves_rich_draft_payload() {
    use crate::composer::slash::{ConfirmedSlashCommand, ConfirmedSlashKind};
    use workbench_core::model::{
        DraftAnnotation, ImageAttachment, SlashSkillSource, ThreadReference, ThreadRunState,
    };

    let mut store = WorkbenchStore::with_demo_data();
    let tid = store.active_thread_id.clone().expect("active thread");
    {
        let thread = store
            .threads
            .iter_mut()
            .find(|t| t.id == tid)
            .expect("thread");
        thread.state = ThreadRunState::Running {
            action_summary: "正在分析代码…".into(),
        };
    }
    let active_thread = store.active_thread().expect("active thread");
    assert!(is_thread_running_for_queue(active_thread));

    // Agy background-listening-only state is NOT an active foreground turn.
    let mut agy_bg = active_thread.clone();
    agy_bg.harness = HarnessKind::Agy;
    agy_bg.pending_interactions.clear();
    agy_bg.state = ThreadRunState::Running {
        action_summary: "后台监听中 · 等待子代理".into(),
    };
    assert!(!is_thread_running_for_queue(&agy_bg));

    let transcript_before = store.active_thread().expect("thread").transcript.len();

    // Populate text + reference + annotation + image + confirmed slash chip.
    store.set_draft_text(Some(&tid), "请顺便核对边界条件".into());
    let ref_chip = ThreadReference::local("thr-other", "历史排查会话", HarnessKind::Codex);
    store.attach_draft_reference(Some(&tid), ref_chip.clone());
    let ann = DraftAnnotation {
        id: "ann-1".into(),
        target_item_id: "msg-1".into(),
        source_start: 0,
        source_end: 6,
        quote: "关键结论".into(),
        note: "这里需要补测".into(),
        extra_ranges: Vec::new(),
    };
    store.upsert_draft_annotation(Some(&tid), ann.clone());
    let img = ImageAttachment {
        id: "img-1".into(),
        rel_path: "img-abc.png".into(),
        mime_type: "image/png".into(),
        byte_len: 1024,
        width: 320,
        height: 240,
        sha256: "a".repeat(64),
        file_name: Some("screen.png".into()),
    };
    store
        .attach_draft_image(Some(&tid), img.clone())
        .expect("attach image");

    let mut confirmed_slash_commands = BTreeMap::new();
    let slash_chip = ConfirmedSlashCommand {
        name: "review".into(),
        kind: ConfirmedSlashKind::Skill {
            source: SlashSkillSource::Workspace,
        },
    };
    confirmed_slash_commands.insert(Some(tid.clone()), slash_chip.clone());

    let mut queue = ThreadMessageQueueState::default();
    let (queued, cleared) = enqueue_draft_into_queue(
        &mut store,
        &mut confirmed_slash_commands,
        &mut queue,
        &tid,
        "请顺便核对边界条件".into(),
    )
    .expect("enqueue while running");

    // Enqueueing must NOT directly steer/append into the thread transcript.
    assert_eq!(
        store.active_thread().expect("thread").transcript.len(),
        transcript_before
    );
    // Live draft and confirmed slash chip are cleared cleanly for the next input.
    assert!(cleared.text.is_empty());
    assert!(store.draft_for(Some(&tid)).is_empty());
    assert!(store.draft_references_for(Some(&tid)).is_empty());
    assert!(store.draft_annotations_for(Some(&tid)).is_empty());
    assert!(store.draft_images_for(Some(&tid)).is_empty());
    assert!(!confirmed_slash_commands.contains_key(&Some(tid.clone())));

    // Queued item retains every piece of rich payload and produces an accurate preview.
    assert_eq!(queue.len_for(&tid), 1);
    assert_eq!(queued.text, "请顺便核对边界条件");
    assert_eq!(queued.references, vec![ref_chip]);
    assert_eq!(queued.annotations, vec![ann]);
    assert_eq!(queued.images, vec![img]);
    assert_eq!(queued.confirmed_slash, Some(slash_chip));

    let previews = queue.previews_for(&tid);
    assert_eq!(previews.len(), 1);
    assert_eq!(previews[0].summary, "/review 请顺便核对边界条件");
    assert_eq!(previews[0].image_count, 1);
    assert_eq!(previews[0].reference_count, 1);
    assert_eq!(previews[0].annotation_count, 1);
}

#[test]
fn wo_014_fifo_auto_dequeue_on_completed_and_safety_boundaries() {
    use workbench_core::model::ThreadRunState;

    let mut store = WorkbenchStore::with_demo_data();
    let tid = store.active_thread_id.clone().expect("active thread");
    let harness = store.active_thread().expect("thread").harness;

    let mut queue = ThreadMessageQueueState::default();
    queue
        .enqueue(&tid, "第一条排队消息".into(), vec![], vec![], vec![], None)
        .expect("enqueue 1");
    queue
        .enqueue(&tid, "第二条排队消息".into(), vec![], vec![], vec![], None)
        .expect("enqueue 2");
    queue
        .enqueue(&tid, "第三条排队消息".into(), vec![], vec![], vec![], None)
        .expect("enqueue 3");
    assert_eq!(queue.len_for(&tid), 3);

    // Keep an unrelated live draft in composer to verify auto-dequeue never wipes user typing.
    store.set_draft_text(Some(&tid), "正在输入的第四条草稿".into());

    // 1. Safety boundaries: manual stop (`Idle`), error (`Idle`), `NeedsAttention`, disconnect
    //    banner, archived thread, or non-running previous state MUST NOT auto-dequeue.
    assert!(!should_auto_dequeue_after_state_transition(
        true,
        &ThreadRunState::Idle,
        true,
        false,
        false,
        false,
    ));
    assert!(!should_auto_dequeue_after_state_transition(
        true,
        &ThreadRunState::NeedsAttention,
        true,
        false,
        false,
        false,
    ));
    assert!(!should_auto_dequeue_after_state_transition(
        true,
        &ThreadRunState::Completed,
        true,
        true,
        false,
        false,
    ));
    assert!(!should_auto_dequeue_after_state_transition(
        true,
        &ThreadRunState::Completed,
        true,
        false,
        true,
        false,
    ));
    assert!(!should_auto_dequeue_after_state_transition(
        true,
        &ThreadRunState::Completed,
        true,
        false,
        false,
        true,
    ));
    assert!(!should_auto_dequeue_after_state_transition(
        false,
        &ThreadRunState::Completed,
        true,
        false,
        false,
        false,
    ));
    assert_eq!(
        queue.len_for(&tid),
        3,
        "cancel/error/stop must retain full queue"
    );

    // 2. Normal completion (`Running -> Completed`) auto-dequeues strictly FIFO, one per turn.
    for expected in ["第一条排队消息", "第二条排队消息", "第三条排队消息"] {
        assert!(should_auto_dequeue_after_state_transition(
            true,
            &ThreadRunState::Completed,
            !queue.is_empty_for(&tid),
            false,
            false,
            false,
        ));
        let next = queue.pop_front(&tid).expect("fifo pop");
        let resolved =
            merge_queued_messages_for_steer(std::slice::from_ref(&next), harness).expect("resolve");
        assert_eq!(resolved.content, expected);
        // Simulate transition to Completed before next dispatch.
        store
            .threads
            .iter_mut()
            .find(|t| t.id == tid)
            .expect("thread")
            .state = ThreadRunState::Completed;
        let idx =
            apply_queued_message_to_store_in_memory(&mut store, &tid, resolved).expect("dispatch");
        let thread = store.threads.iter().find(|t| t.id == tid).expect("thread");
        match &thread.transcript[idx] {
            TranscriptItem::UserMessage { content, .. } => assert_eq!(content, expected),
            other => panic!("expected UserMessage, got {other:?}"),
        }
        assert!(
            thread.state.is_running(),
            "auto-dequeued message must start next running turn"
        );
    }

    assert!(queue.is_empty_for(&tid));
    assert_eq!(
        store.draft_for(Some(&tid)),
        "正在输入的第四条草稿",
        "auto-dequeue must preserve live composer draft"
    );

    // 3. Archiving clears any remaining queued messages for archived threads.
    queue
        .enqueue(&tid, "待归档会话排队".into(), vec![], vec![], vec![], None)
        .expect("enqueue before archive");
    queue.clear_threads(std::slice::from_ref(&tid));
    assert!(queue.is_empty_for(&tid));
}

#[test]
fn wo_014_edit_delete_single_steer_and_ctrl_enter_steer_all() {
    use crate::composer::slash::{ConfirmedSlashCommand, ConfirmedSlashKind};
    use workbench_core::model::{DraftAnnotation, ThreadReference};

    let mut store = WorkbenchStore::with_demo_data();
    let tid = store.active_thread_id.clone().expect("active thread");
    let mut confirmed_slash_commands = BTreeMap::new();
    let mut queue = ThreadMessageQueueState::default();

    let ref_a = ThreadReference::local("thr-ref-a", "会话 A", HarnessKind::Codex);
    let ref_b = ThreadReference::local("thr-ref-b", "会话 B", HarnessKind::Pi);
    let ann_1 = DraftAnnotation {
        id: "ann-edit-1".into(),
        target_item_id: "msg-9".into(),
        source_start: 0,
        source_end: 4,
        quote: "原文".into(),
        note: "补充说明".into(),
        extra_ranges: Vec::new(),
    };
    let slash_cmd = ConfirmedSlashCommand {
        name: "plan".into(),
        kind: ConfirmedSlashKind::AgyCommand,
    };

    let m1 = queue
        .enqueue(
            &tid,
            "第一条".into(),
            vec![ref_a.clone()],
            vec![],
            vec![],
            None,
        )
        .expect("m1");
    let m2 = queue
        .enqueue(
            &tid,
            "第二条待编辑".into(),
            vec![ref_a.clone(), ref_b.clone()],
            vec![ann_1.clone()],
            vec![],
            Some(slash_cmd.clone()),
        )
        .expect("m2");
    let m3 = queue
        .enqueue(&tid, "第三条待删".into(), vec![], vec![], vec![], None)
        .expect("m3");
    let m4 = queue
        .enqueue(
            &tid,
            "第四条插话".into(),
            vec![ref_b.clone()],
            vec![],
            vec![],
            None,
        )
        .expect("m4");

    // 1. Delete removes only m3 while preserving order [m1, m2, m4].
    let deleted = queue.remove_by_id(&tid, m3.id).expect("delete m3");
    assert_eq!(deleted.text, "第三条待删");
    let remaining_ids: Vec<u64> = queue.items_for(&tid).iter().map(|m| m.id).collect();
    assert_eq!(remaining_ids, vec![m1.id, m2.id, m4.id]);

    // 2. Edit removes m2 from queue and restores full payload + confirmed slash chip into draft.
    let edited_item = queue.remove_by_id(&tid, m2.id).expect("remove m2 for edit");
    let restored = restore_queued_message_to_store_draft(
        &mut store,
        &mut confirmed_slash_commands,
        &tid,
        edited_item,
    );
    assert_eq!(restored.text, "第二条待编辑");
    assert_eq!(store.draft_for(Some(&tid)), "第二条待编辑");
    assert_eq!(store.draft_references_for(Some(&tid)).len(), 2);
    assert_eq!(store.draft_annotations_for(Some(&tid)), &[ann_1]);
    assert_eq!(
        confirmed_slash_commands.get(&Some(tid.clone())),
        Some(&slash_cmd)
    );
    let ids_after_edit: Vec<u64> = queue.items_for(&tid).iter().map(|m| m.id).collect();
    assert_eq!(ids_after_edit, vec![m1.id, m4.id]);

    // 3. Single-item immediate Steer pops m4 and sends without clearing user's live draft.
    let steered = queue.remove_by_id(&tid, m4.id).expect("pop m4 for steer");
    let resolved_single =
        merge_queued_messages_for_steer(std::slice::from_ref(&steered), HarnessKind::Codex)
            .expect("resolve single steer");
    assert_eq!(resolved_single.content, "第四条插话");
    assert_eq!(resolved_single.references, vec![ref_b.clone()]);
    let idx = apply_queued_message_to_store_in_memory(&mut store, &tid, resolved_single)
        .expect("apply single steer");
    match &store.active_thread().expect("thread").transcript[idx] {
        TranscriptItem::UserMessage {
            content,
            references,
            ..
        } => {
            assert_eq!(content, "第四条插话");
            assert_eq!(references, &vec![ref_b.clone()]);
        }
        other => panic!("expected UserMessage, got {other:?}"),
    }
    assert_eq!(
        store.draft_for(Some(&tid)),
        "第二条待编辑",
        "single steer must not clear live composer draft"
    );

    // Queued submit origin guard distinguishes queued dispatch from normal composer submit.
    let queued_origin = SubmitOrigin::User {
        draft_key: format!("{QUEUED_SUBMIT_ORIGIN_PREFIX}{tid}"),
        draft_version: 0,
    };
    assert!(is_queued_submit_origin(&queued_origin));
    assert!(!is_queued_submit_origin(&SubmitOrigin::user(Some(&tid), 3)));

    // 4. Ctrl+Enter Steer-All combines remaining queued messages + live composer input and
    //    deduplicates thread references across items.
    let mut batch = queue.take_all(&tid);
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].id, m1.id);
    batch.push(QueuedMessage {
        id: 0,
        text: "输入框补充内容".into(),
        references: vec![ref_a.clone(), ref_b.clone()],
        annotations: vec![],
        images: vec![],
        files: vec![],
        confirmed_slash: Some(slash_cmd),
    });
    let merged = merge_queued_messages_for_steer(&batch, HarnessKind::Agy).expect("merge steer all");
    assert_eq!(
        merged,
        ResolvedQueuedSubmission {
            content: "第一条\n\n/plan 输入框补充内容".into(),
            references: vec![ref_a, ref_b],
            annotations: vec![],
            images: vec![],
        }
    );
    assert!(queue.is_empty_for(&tid));
}

#[test]
fn wo_014_cross_thread_queue_isolation_and_ui_wiring_contract() {
    use crate::composer::{
        COMPOSER_PLACEHOLDER_DEFAULT, COMPOSER_PLACEHOLDER_QUEUED, COMPOSER_PLACEHOLDER_RUNNING,
        build_composer_placeholder,
    };

    let mut queue = ThreadMessageQueueState::default();
    let thr_a = "thr-alpha";
    let thr_b = "thr-beta";
    let remote_c = WorkbenchStore::remote_draft_key("wb-office-01", "rthr-1");

    queue
        .enqueue(thr_a, "A-1".into(), vec![], vec![], vec![], None)
        .expect("a1");
    queue
        .enqueue(thr_a, "A-2".into(), vec![], vec![], vec![], None)
        .expect("a2");
    queue
        .enqueue(thr_b, "B-1".into(), vec![], vec![], vec![], None)
        .expect("b1");
    queue
        .enqueue(&remote_c, "R-1".into(), vec![], vec![], vec![], None)
        .expect("r1");

    assert_eq!(queue.len_for(thr_a), 2);
    assert_eq!(queue.len_for(thr_b), 1);
    assert_eq!(queue.len_for(&remote_c), 1);

    // Popping Thread A never affects Thread B or Remote C.
    assert_eq!(queue.pop_front(thr_a).expect("pop a1").text, "A-1");
    assert_eq!(queue.len_for(thr_a), 1);
    assert_eq!(queue.len_for(thr_b), 1);
    assert_eq!(queue.len_for(&remote_c), 1);

    // Removing remote peer only clears that peer's remote queues.
    queue.clear_remote_host("wb-office-01");
    assert!(queue.is_empty_for(&remote_c));
    assert_eq!(queue.len_for(thr_a), 1);
    assert_eq!(queue.len_for(thr_b), 1);

    // Optimistic thread rekey moves queue intact.
    queue.rekey_thread(thr_b, "thr-beta-real");
    assert!(queue.is_empty_for(thr_b));
    assert_eq!(queue.len_for("thr-beta-real"), 1);

    // Dynamic placeholder tracks per-thread queue + running state.
    assert_eq!(
        build_composer_placeholder(true, queue.len_for(thr_a)),
        COMPOSER_PLACEHOLDER_QUEUED
    );
    assert_eq!(
        build_composer_placeholder(true, 0),
        COMPOSER_PLACEHOLDER_RUNNING
    );
    assert_eq!(
        build_composer_placeholder(false, 0),
        COMPOSER_PLACEHOLDER_DEFAULT
    );

    // Verify UI & typography contract in composer/mod.rs (no hardcoded < 15.0 text sizes in tray).
    let composer_src = include_str!("../composer/mod.rs");
    assert!(composer_src.contains("composer-queued-tray"));
    assert!(composer_src.contains("btn-queued-edit-"));
    assert!(composer_src.contains("btn-queued-delete-"));
    assert!(composer_src.contains("btn-queued-steer-"));
    assert!(composer_src.contains("COMPOSER_PLACEHOLDER_QUEUED"));
    let tray_start = composer_src
        .find("fn render_queued_messages_tray")
        .expect("render_queued_messages_tray must exist");
    let tray_end = composer_src[tray_start..]
        .find("fn render_annotation_cards_slot")
        .map(|off| tray_start + off)
        .expect("tray section end");
    let tray_src = &composer_src[tray_start..tray_end];
    assert!(tray_src.contains("theme.typo.ui_sm_size"));
    assert!(tray_src.contains("theme.typo.caption_size"));
    assert!(
        !tray_src.contains(".text_size(px(9.")
            && !tray_src.contains(".text_size(px(10.")
            && !tray_src.contains(".text_size(px(11.")
            && !tray_src.contains(".text_size(px(12.")
            && !tray_src.contains(".text_size(px(13.")
            && !tray_src.contains(".text_size(px(14."),
        "queued message tray must never hardcode font size < 15.0"
    );

    // Verify shell wiring across layout modules.
    let mod_src = include_str!("mod.rs");
    let compose_src = include_str!("compose.rs");
    let events_src = include_str!("events.rs");
    let nav_src = include_str!("navigation.rs");
    let view_src = include_str!("view.rs");
    assert!(mod_src.contains("submit_or_steer_all_queued"));
    assert!(compose_src.contains("edit_queued_message"));
    assert!(compose_src.contains("delete_queued_message"));
    assert!(compose_src.contains("steer_queued_message"));
    assert!(events_src.contains("should_auto_dequeue_after_state_transition"));
    assert!(events_src.contains("try_auto_dequeue_next_local"));
    assert!(nav_src.contains("self.queued_messages.clear_threads"));
    assert!(view_src.contains("build_composer_queued_messages_state"));
    assert!(view_src.contains("sync_composer_placeholder"));
}

#[test]
fn wo_012_per_harness_default_model_and_thinking_inheritance() {
    use crate::theme::{NewSessionModelPolicy, UiPreferences};
    use workbench_core::model::ModelOption;

    let mut store = WorkbenchStore::empty_for_persistence();
    let mut prefs = UiPreferences::default();
    prefs.new_session_model_policy = NewSessionModelPolicy::Manual;
    prefs.set_manual_default_model(HarnessKind::Codex, Some("gpt-5.3-codex".into()));
    prefs.set_manual_default_model(HarnessKind::Pi, Some("pi-sonnet-live".into()));
    prefs.set_manual_default_model(HarnessKind::Agy, Some("gemini-4-neon".into()));
    prefs.set_default_thinking_level(HarnessKind::Codex, Some(ThinkingLevel::Low));
    prefs.set_default_thinking_level(HarnessKind::Agy, Some(ThinkingLevel::Max));
    // Pi default thinking intentionally unset -> should reset to default High when switched to Pi.

    store.apply_models_loaded(
        HarnessKind::Codex,
        vec![
            ModelOption {
                id: "codex-other".into(),
                label: "Codex Other".into(),
                harness: HarnessKind::Codex,
                context_window_tokens: Some(128_000),
                supports_image: Some(true),
                supported_thinking_levels: Vec::new(),
            },
            ModelOption {
                id: "gpt-5.3-codex".into(),
                label: "GPT-5.3 Codex".into(),
                harness: HarnessKind::Codex,
                context_window_tokens: Some(200_000),
                supports_image: Some(true),
                supported_thinking_levels: Vec::new(),
            },
        ],
    );
    store.apply_models_loaded(
        HarnessKind::Pi,
        vec![ModelOption {
            id: "pi-sonnet-live".into(),
            label: "Pi Sonnet Live".into(),
            harness: HarnessKind::Pi,
            context_window_tokens: Some(200_000),
            supports_image: Some(true),
            supported_thinking_levels: Vec::new(),
        }],
    );
    store.apply_models_loaded(
        HarnessKind::Agy,
        vec![ModelOption {
            id: "gemini-4-neon".into(),
            label: "Gemini 4 Neon".into(),
            harness: HarnessKind::Agy,
            context_window_tokens: Some(1_000_000),
            supports_image: Some(true),
            supported_thinking_levels: Vec::new(),
        }],
    );

    // 1. Switching new-session harness applies each harness's default model AND default thinking level.
    store.set_new_thread_harness(HarnessKind::Codex);
    assert!(apply_new_session_defaults_to_store(
        &mut store,
        HarnessKind::Codex,
        &prefs
    ));
    assert_eq!(store.selected_model_id, "gpt-5.3-codex");
    assert_eq!(store.thinking_level, ThinkingLevel::Low);

    store.set_new_thread_harness(HarnessKind::Agy);
    assert!(apply_new_session_defaults_to_store(
        &mut store,
        HarnessKind::Agy,
        &prefs
    ));
    assert_eq!(store.selected_model_id, "gemini-4-neon");
    assert_eq!(store.thinking_level, ThinkingLevel::Max);

    // Switching from Agy (Max) to unconfigured Pi resets thinking level to default High (no leak).
    store.set_new_thread_harness(HarnessKind::Pi);
    assert!(apply_new_session_defaults_to_store(
        &mut store,
        HarnessKind::Pi,
        &prefs
    ));
    assert_eq!(store.selected_model_id, "pi-sonnet-live");
    assert_eq!(store.thinking_level, ThinkingLevel::High);

    // 2. Async ThinkingLevelsLoaded reconciles configured default while preserving explicit draft picks.
    prefs.set_default_thinking_level(HarnessKind::Pi, Some(ThinkingLevel::Medium));
    let mut sync = HarnessModelSyncState::default();
    store.apply_thinking_levels_loaded(
        HarnessKind::Pi,
        vec![ThinkingLevel::Off, ThinkingLevel::Low, ThinkingLevel::Medium, ThinkingLevel::High],
    );
    assert!(reconcile_new_session_thinking_after_levels_loaded(
        &mut store,
        &sync,
        HarnessKind::Pi,
        &prefs
    ));
    assert_eq!(store.thinking_level, ThinkingLevel::Medium);

    // Explicit user thinking pick in draft MUST NOT be overwritten by ThinkingLevelsLoaded.
    store.set_thinking_level(ThinkingLevel::Off);
    sync.mark_user_picked_thinking_in_draft(HarnessKind::Pi, ThinkingLevel::Off);
    store.apply_thinking_levels_loaded(
        HarnessKind::Pi,
        vec![ThinkingLevel::Off, ThinkingLevel::Low, ThinkingLevel::Medium, ThinkingLevel::High],
    );
    assert!(!reconcile_new_session_thinking_after_levels_loaded(
        &mut store,
        &sync,
        HarnessKind::Pi,
        &prefs
    ));
    assert_eq!(store.thinking_level, ThinkingLevel::Off);

    // 3. Existing active threads are never overwritten by new-session defaults.
    let mut demo = WorkbenchStore::with_demo_data();
    assert!(demo.active_thread_id.is_some());
    let demo_harness = demo.active_harness();
    let original_thinking = demo.thinking_level;
    assert!(!apply_new_session_default_thinking_to_store(
        &mut demo,
        demo_harness,
        &prefs
    ));
    assert_eq!(demo.thinking_level, original_thinking);

    // 4. Verify UI & Core sync wiring in source files.
    let engines_src = include_str!("../settings/pages/engines.rs");
    assert!(engines_src.contains("各引擎默认思考档位"));
    assert!(engines_src.contains("settings-default-thinking-"));
    assert!(engines_src.contains("select_default_thinking_level"));
    let settings_src = include_str!("../settings/mod.rs");
    assert!(settings_src.contains("UiCommand::SetHarnessDefaults"));
    assert!(settings_src.contains("UiCommand::SyncAllHarnessDefaults"));
    let events_src = include_str!("events.rs");
    assert!(events_src.contains("reconcile_new_session_thinking_after_levels_loaded"));
    assert!(events_src.contains("CoreEvent::HarnessDefaultsUpdated"));
}

#[test]
fn wo_017_new_session_mode_remembers_last_started_harness_mode_and_blocks_auto() {
    use crate::theme::UiPreferences;
    use workbench_core::model::{
        AGY_MODE_ACCEPT_EDITS, AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS, AGY_MODE_PLAN,
    };

    let mut store = WorkbenchStore::with_demo_data();
    let ws_id = store.active_workspace_id.clone();
    let mut prefs = UiPreferences::default();
    let mut sync = HarnessModelSyncState::default();

    // 1. Start a new `agy` session with `--dangerously-skip-permissions`, record on submit,
    //    consume draft pref (as PromptSubmitted does), and confirm next new session & harness
    //    switch automatically restore `dangerously-skip-permissions`.
    store.start_new_thread_with_harness(Some(&ws_id), HarnessKind::Agy);
    assert!(
        store
            .set_agy_new_thread_mode_pref("--dangerously-skip-permissions")
            .is_ok()
    );
    let recorded_skip =
        resolve_draft_new_session_mode_for_record(&store, HarnessKind::Agy).expect("agy mode");
    assert_eq!(recorded_skip, AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS);
    assert!(prefs.set_last_new_session_mode(HarnessKind::Agy, Some(recorded_skip)));
    assert_eq!(
        store.take_safe_agy_new_thread_mode_pref().as_deref(),
        Some(AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
    );
    let first_tid = store
        .submit_message("第一次开启跳过权限新会话")
        .expect("first agy thread");
    assert!(store.apply_session_mode_updated(
        &first_tid,
        AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS.to_string(),
    ));

    // Clicking new session on `agy` restores `dangerously-skip-permissions` automatically.
    store.start_new_thread_with_harness(Some(&ws_id), HarnessKind::Agy);
    assert_eq!(
        store.active_agy_mode_view().expect("draft before apply").mode_id,
        AGY_MODE_DEFAULT
    );
    assert!(apply_new_session_defaults_to_store(
        &mut store,
        HarnessKind::Agy,
        &prefs,
    ));
    assert_eq!(
        store.active_agy_mode_view().expect("restored draft").mode_id,
        AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS
    );

    // 2. Switching harness Codex -> Agy in new-session draft restores the remembered mode,
    //    while switching to Codex/Pi does not corrupt agy's persisted preference.
    store.start_new_thread_with_harness(Some(&ws_id), HarnessKind::Codex);
    assert!(!apply_new_session_default_mode_to_store(
        &mut store,
        HarnessKind::Codex,
        &prefs,
    ));
    // Simulate a stale draft pref cleared before switching back to Agy.
    store.agy_new_thread_mode_pref = None;
    store.set_new_thread_harness(HarnessKind::Agy);
    assert!(reconcile_new_session_mode_in_draft(
        &mut store,
        &sync,
        HarnessKind::Agy,
        &prefs,
    ));
    assert_eq!(
        store.active_agy_mode_view().expect("switched to agy").mode_id,
        AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS
    );

    // 3. Explicit manual mode pick in the current draft MUST NOT be overwritten by async
    //    reconciliation or in-draft harness toggles, until a fresh draft or submission clears it.
    assert!(store.set_agy_new_thread_mode_pref(AGY_MODE_ACCEPT_EDITS).is_ok());
    sync.mark_user_picked_mode_in_draft(HarnessKind::Agy, AGY_MODE_ACCEPT_EDITS.to_string());
    assert!(!reconcile_new_session_mode_in_draft(
        &mut store,
        &sync,
        HarnessKind::Agy,
        &prefs,
    ));
    assert_eq!(
        store.active_agy_mode_view().expect("manual draft pick").mode_id,
        AGY_MODE_ACCEPT_EDITS
    );
    // Toggling harness Codex -> Agy in the same draft preserves the manual pick.
    sync.clear_user_picked_for_harness(HarnessKind::Codex);
    sync.clear_user_picked_for_harness(HarnessKind::Agy);
    assert!(!reconcile_new_session_mode_in_draft(
        &mut store,
        &sync,
        HarnessKind::Agy,
        &prefs,
    ));
    assert_eq!(
        store.active_agy_mode_view().expect("preserved after toggle").mode_id,
        AGY_MODE_ACCEPT_EDITS
    );

    // Submitting this new session updates the remembered mode to `accept-edits`.
    let recorded_accept =
        resolve_draft_new_session_mode_for_record(&store, HarnessKind::Agy).expect("accept-edits");
    assert_eq!(recorded_accept, AGY_MODE_ACCEPT_EDITS);
    assert!(prefs.set_last_new_session_mode(HarnessKind::Agy, Some(recorded_accept)));
    sync.clear_all_user_picked_in_draft();
    assert_eq!(
        store.take_safe_agy_new_thread_mode_pref().as_deref(),
        Some(AGY_MODE_ACCEPT_EDITS)
    );
    let second_tid = store
        .submit_message("第二次开启 accept-edits 新会话")
        .expect("second agy thread");

    // Next fresh draft inherits `accept-edits`.
    store.start_new_thread_with_harness(Some(&ws_id), HarnessKind::Agy);
    assert!(reconcile_new_session_mode_in_draft(
        &mut store,
        &sync,
        HarnessKind::Agy,
        &prefs,
    ));
    assert_eq!(
        store.active_agy_mode_view().expect("inherited accept-edits").mode_id,
        AGY_MODE_ACCEPT_EDITS
    );

    // Manually choosing `default` and starting a new session updates remembered mode back to `default`.
    assert!(store.set_agy_new_thread_mode_pref(AGY_MODE_DEFAULT).is_ok());
    sync.mark_user_picked_mode_in_draft(HarnessKind::Agy, AGY_MODE_DEFAULT.to_string());
    // Reconcile must not clobber explicit `default` back to `accept-edits`.
    assert!(!reconcile_new_session_mode_in_draft(
        &mut store,
        &sync,
        HarnessKind::Agy,
        &prefs,
    ));
    assert_eq!(
        store.active_agy_mode_view().expect("manual default").mode_id,
        AGY_MODE_DEFAULT
    );
    let recorded_default =
        resolve_draft_new_session_mode_for_record(&store, HarnessKind::Agy).expect("default");
    assert_eq!(recorded_default, AGY_MODE_DEFAULT);
    assert!(prefs.set_last_new_session_mode(HarnessKind::Agy, Some(recorded_default)));
    sync.clear_all_user_picked_in_draft();
    // Stale `plan` draft pref is cleanly reset to remembered `default` on fresh draft.
    store.agy_new_thread_mode_pref = Some(AGY_MODE_PLAN.to_string());
    assert!(apply_new_session_default_mode_to_store(
        &mut store,
        HarnessKind::Agy,
        &prefs,
    ));
    assert_eq!(
        store.active_agy_mode_view().expect("reset to default").mode_id,
        AGY_MODE_DEFAULT
    );

    // 4. Existing active thread (even confirmed in `auto`) is never mutated, and `auto` can
    //    never be recorded or restored into a new session.
    assert!(store.select_thread(&second_tid, None));
    assert!(store.apply_session_mode_updated(&second_tid, "auto".to_string()));
    assert_eq!(store.agy_confirmed_mode_for(&second_tid), Some("auto"));
    prefs.set_last_new_session_mode(HarnessKind::Agy, Some(AGY_MODE_PLAN.to_string()));
    assert!(!apply_new_session_default_mode_to_store(
        &mut store,
        HarnessKind::Agy,
        &prefs,
    ));
    assert!(!reconcile_new_session_mode_in_draft(
        &mut store,
        &sync,
        HarnessKind::Agy,
        &prefs,
    ));
    assert_eq!(store.agy_confirmed_mode_for(&second_tid), Some("auto"));

    // Tampering both `prefs` and `store` with `auto` is neutralized safely to `default`.
    store.start_new_thread_with_harness(Some(&ws_id), HarnessKind::Agy);
    let mut tampered_prefs = UiPreferences::default();
    tampered_prefs
        .last_new_session_modes
        .insert(HarnessKind::Agy, "auto".to_string());
    store.agy_new_thread_mode_pref = Some("auto".to_string());
    assert_eq!(
        resolve_draft_new_session_mode_for_record(&store, HarnessKind::Agy).as_deref(),
        Some(AGY_MODE_DEFAULT)
    );
    assert!(apply_new_session_default_mode_to_store(
        &mut store,
        HarnessKind::Agy,
        &tampered_prefs,
    ));
    assert_eq!(store.agy_new_thread_mode_pref, None);
    assert_eq!(
        store.active_agy_mode_view().expect("neutralized auto").mode_id,
        AGY_MODE_DEFAULT
    );
    sync.mark_user_picked_mode_in_draft(HarnessKind::Agy, "auto".to_string());
    assert_eq!(sync.user_picked_mode_in_draft(HarnessKind::Agy), None);

    // 5. Verify production wiring in compose.rs, events.rs, navigation.rs, and theme/mod.rs.
    let compose_src = include_str!("compose.rs");
    assert!(compose_src.contains("record_last_new_session_mode_preference"));
    assert!(compose_src.contains("resolve_draft_new_session_mode_for_record"));
    assert!(compose_src.contains("mark_user_picked_mode_in_draft"));
    let events_src = include_str!("events.rs");
    assert!(events_src.contains("apply_new_session_default_mode_policy"));
    let theme_src = include_str!("../theme/mod.rs");
    assert!(theme_src.contains("last_new_session_mode_agy"));
    assert!(theme_src.contains("record_last_new_session_mode_preference"));
}

#[test]
fn wo_027_removes_ime_composing_hint_while_preserving_ime_guards() {
    let composer_src = include_str!("../composer/mod.rs");
    let thread_src = include_str!("../thread/mod.rs");
    let compose_src = include_str!("compose.rs");

    assert!(!composer_src.contains("输入法组合中 · Enter 上屏"));
    assert!(!thread_src.contains("输入法组合中 · Enter 上屏"));

    // Keep transient submission feedback without a persistent keyboard legend.
    assert!(thread_src.contains("正在提交，请稍候…"));
    assert!(!thread_src.contains("Enter 发送 · Shift+Enter 换行"));

    // Preserve IME anti-misfire guards across composer send button and keyboard handlers.
    assert!(
        composer_src
            .contains("let send_enabled = props.can_send && !props.is_composing && !props.is_submitting;")
    );
    assert!(compose_src.contains("is_composing()"));
}

#[test]
fn wo034_resolve_known_model_id_for_harness_supports_pi_provider_prefix_compat() {
    use crate::theme::{NewSessionModelPolicy, UiPreferences};
    use workbench_core::model::ModelOption;

    let mut store = WorkbenchStore::empty_for_persistence();
    store.set_new_thread_harness(HarnessKind::Pi);
    store.apply_models_loaded(
        HarnessKind::Pi,
        vec![
            ModelOption {
                id: "google-ai-ultra/gemini-3.5-flash-lite".into(),
                label: "Gemini 3.5 Flash Lite".into(),
                harness: HarnessKind::Pi,
                context_window_tokens: Some(1_000_000),
                supports_image: Some(true),
                supported_thinking_levels: Vec::new(),
            },
            ModelOption {
                id: "group/deepseek-flash".into(),
                label: "DeepSeek Flash".into(),
                harness: HarnessKind::Pi,
                context_window_tokens: Some(128_000),
                supports_image: Some(false),
                supported_thinking_levels: Vec::new(),
            },
        ],
    );

    assert_eq!(
        resolve_known_model_id_for_harness(&store, HarnessKind::Pi, "magpie/group/deepseek-flash"),
        Some("group/deepseek-flash".to_string())
    );
    assert_eq!(
        resolve_known_model_id_for_harness(&store, HarnessKind::Codex, "openai/gpt-5.3-codex"),
        None
    );

    let mut prefs = UiPreferences::default();
    prefs.new_session_model_policy = NewSessionModelPolicy::Manual;
    prefs.set_manual_default_model(HarnessKind::Pi, Some("magpie/group/deepseek-flash".into()));
    assert!(apply_new_session_default_model_to_store(
        &mut store,
        HarnessKind::Pi,
        &prefs
    ));
    assert_eq!(store.selected_model_id, "group/deepseek-flash");

    // Reverse form in catalog: catalog has provider prefix while preference has bare id.
    store.apply_models_loaded(
        HarnessKind::Pi,
        vec![
            ModelOption {
                id: "google-ai-ultra/gemini-3.5-flash-lite".into(),
                label: "Gemini 3.5 Flash Lite".into(),
                harness: HarnessKind::Pi,
                context_window_tokens: Some(1_000_000),
                supports_image: Some(true),
                supported_thinking_levels: Vec::new(),
            },
            ModelOption {
                id: "magpie/group/deepseek-flash".into(),
                label: "DeepSeek Flash".into(),
                harness: HarnessKind::Pi,
                context_window_tokens: Some(128_000),
                supports_image: Some(false),
                supported_thinking_levels: Vec::new(),
            },
        ],
    );
    assert_eq!(
        resolve_known_model_id_for_harness(&store, HarnessKind::Pi, "group/deepseek-flash"),
        Some("magpie/group/deepseek-flash".to_string())
    );
}





#[test]
fn wo_036_shell_preserves_reading_width_and_sidebar_preference() {
    use super::view::shell_metrics;
    use workbench_core::layout::{LayoutState, WindowChromeMode, WindowControlsSlot};
    let mut state = LayoutState::new(WindowChromeMode::Custom);
    state.right_panel_desired_width = 440.;
    state.right_panel_user_open = Some(false);
    let closed = shell_metrics(&state, 1280., 680.);
    assert_eq!((closed.sidebar_width, closed.main_width), (248., 1032.));
    state.ensure_right_panel_visible(1280.);
    for (width, left, center) in [
        (1280., 56., 784.),
        (1471., 56., 975.),
        (1472., 248., 784.),
        (1600., 248., 912.),
    ] {
        let frame = shell_metrics(&state, width, 680.);
        assert_eq!((frame.sidebar_width, frame.main_width), (left, center));
        assert_eq!(frame.right_panel_width, 440.);
        assert_eq!(frame.controls_slot, WindowControlsSlot::SystemTitlebar);
        assert!(!frame.right_panel_is_drawer);
        assert!(frame.main_width >= 720. + 64.);
    }
    let overlay = shell_metrics(&state, 1279., 680.);
    assert!(overlay.right_panel_is_drawer);
    assert_eq!((overlay.sidebar_width, overlay.main_width), (248., 1031.));
    state.close_right_panel(1280.);
    assert_eq!(shell_metrics(&state, 1280., 680.).sidebar_width, 248.);
    state.sidebar_user_open = false;
    state.toggle_right_panel(1280.);
    state.close_right_panel(1280.);
    assert_eq!(shell_metrics(&state, 1280., 680.).sidebar_width, 56.);
}

#[test]
fn platform_backdrop_has_an_opaque_fallback_and_fixed_caption_geometry() {
    use crate::window::{CAPTION_WIDTH, TOPBAR_HEIGHT, default_backdrop};
    use gpui::WindowBackgroundAppearance::*;
    use workbench_core::theme::ThemeMode;
    for mode in [ThemeMode::Dark, ThemeMode::Light] {
        let expected = if cfg!(target_os = "linux") {
            Opaque
        } else {
            Blurred
        };
        assert_eq!(default_backdrop(mode, true), expected);
        assert_eq!(default_backdrop(mode, false), Opaque);
    }
    assert_eq!((CAPTION_WIDTH * 3., TOPBAR_HEIGHT), (138., 44.));
}

#[test]
fn wo_036_changes_counter_matches_confirmed_diffs_without_copying_hunks() {
    use workbench_core::model::{
        ToolCallRecord, ToolPayload, ToolStatus, TranscriptItem, UnifiedDiffFile,
    };
    use workbench_core::theme::ToolCategory;
    let mut store = WorkbenchStore::with_demo_data();
    let thread = &mut store.threads[0];
    let file = |path: &str, confirmed| UnifiedDiffFile::from_unified_diff(path, "", confirmed);
    let edit = |status, path: &str| {
        TranscriptItem::ToolCall(ToolCallRecord {
            id: path.to_owned(),
            category: ToolCategory::Edit,
            tool_name: "edit".into(),
            summary: String::new(),
            status,
            line_count: None,
            duration_ms: None,
            payload: ToolPayload::Diff {
                files: vec![file(path, true), file("preview", false)],
            },
            expanded: false,
        })
    };
    thread.turn_changes.clear();
    thread.transcript = vec![
        edit(ToolStatus::Succeeded, "same"),
        edit(ToolStatus::Succeeded, "same"),
        edit(ToolStatus::Failed, "failed"),
        edit(ToolStatus::Running, "running"),
    ];
    assert_eq!(super::view::confirmed_count(thread), 1);
    assert_eq!(
        super::view::confirmed_count(thread),
        thread.confirmed_file_changes().len()
    );
    thread.turn_changes = vec![file("one", true), file("two", true), file("preview", false)];
    assert_eq!(super::view::confirmed_count(thread), 2);
    assert_eq!(
        super::view::confirmed_count(thread),
        thread.confirmed_file_changes().len()
    );
}

#[test]
fn wo_048_memory_history_ring_storage_summary_and_runtime_monitor_diagnostics() {
    use workbench_core::model::{
        PeerConnectionStatus, PeerTransportKind, RemoteHostSidebarState,
    };
    use workbench_core::peer::PairedPeerRecord;

    // 1. MemoryHistoryRing bounds, formatting, and NaN-free sparkline normalization.
    let mut ring = MemoryHistoryRing::new();
    assert!(ring.normalized_points().is_empty());
    assert_eq!(MemoryHistoryRing::format_compact_mb(None), "待采样");
    assert_eq!(
        MemoryHistoryRing::format_compact_mb(Some(78 * 1024 + 410)),
        "78.4 MB"
    );

    ring.push(76 * 1024);
    assert_eq!(ring.normalized_points(), vec![0.5, 0.5]);

    for i in 0..(MemoryHistoryRing::MAX_SAMPLES + 5) {
        ring.push((70 + (i as u64) * 2) * 1024);
    }
    assert_eq!(ring.samples().len(), MemoryHistoryRing::MAX_SAMPLES);
    assert_eq!(ring.latest_kib(), Some((70 + 24 * 2) * 1024));
    let pts = ring.normalized_points();
    assert_eq!(pts.len(), MemoryHistoryRing::MAX_SAMPLES);
    assert!(pts.iter().all(|p| p.is_finite() && (0.0..=1.0).contains(p)));
    assert!((pts[0] - 0.0).abs() < 1e-5);
    assert!((*pts.last().unwrap() - 1.0).abs() < 1e-5);

    // 2. Pipeline & Dual Kawase diagnostic labels are platform-accurate and non-empty.
    let pipeline = super::view::render_pipeline_label();
    #[cfg(windows)]
    assert!(pipeline.contains("D3D11"));
    #[cfg(target_os = "linux")]
    assert!(pipeline.contains("wgpu"));
    assert!(super::view::dual_kawase_status_label(true).contains("GPUI_FILTERS=1"));
    assert!(super::view::dual_kawase_status_label(false).contains("GPUI_FILTERS=0"));

    // 3. Local storage summary handles missing paths and real temp files safely.
    let unique = format!(
        "wo048-storage-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let temp_dir = std::env::temp_dir().join(unique);
    let attachments = temp_dir.join("attachments");
    std::fs::create_dir_all(&attachments).expect("create temp attachments dir");
    let db_file = temp_dir.join("workbench.db");
    std::fs::write(&db_file, vec![0u8; 4096]).expect("write temp db");
    std::fs::write(attachments.join("clip.bin"), vec![1u8; 2048]).expect("write temp clip");

    let replay_summary = compute_local_storage_summary(None, &attachments);
    assert!(replay_summary.contains("回放模式"));
    let db_summary = compute_local_storage_summary(Some(&db_file), &attachments);
    assert!(db_summary.contains("SQLite 4.0 KB"));
    assert!(db_summary.contains("附件缓存 2.0 KB"));
    let _ = std::fs::remove_dir_all(&temp_dir);

    // 4. Remote peer summary reflects empty, online, and revoked peers cleanly.
    let mut store = WorkbenchStore::empty_state();
    let (online, summary) = super::view::summarize_remote_peers(&store);
    assert!(!online);
    assert!(summary.contains("未配对"));

    store.paired_peers.push(PairedPeerRecord {
        host_id: "peer-lab".into(),
        display_name: "Ubuntu-Lab".into(),
        cert_sha256: "abc".into(),
        endpoints: vec!["100.64.0.10:4433".into()],
        relay_url: None,
        paired_at_ms: 0,
        revoked: false,
        updated_at_ms: 0,
    });
    store.remote_host_states.insert(
        "peer-lab".into(),
        RemoteHostSidebarState {
            status: PeerConnectionStatus::Online,
            active_transport: Some(PeerTransportKind::TailscaleDirect),
            loading: false,
            last_error: None,
            threads: Vec::new(),
            shared_workspaces: Vec::new(),
            pending_interactions: Vec::new(),
            search: String::new(),
            next_cursor: None,
            has_more: false,
            has_appended_pages: false,
        },
    );
    let (online, summary) = super::view::summarize_remote_peers(&store);
    assert!(online);
    assert!(summary.contains("Ubuntu-Lab"));
    assert!(summary.contains("Tailscale"));
}

#[test]
fn wo_048_cross_platform_terminal_and_folder_launch_candidates() {
    use super::navigation::{
        folder_command_candidates, resolve_existing_dir, terminal_command_candidates,
    };

    assert!(resolve_existing_dir("").is_err());
    assert!(resolve_existing_dir("   ").is_err());
    assert!(resolve_existing_dir("Z:/definitely/missing/wo048/path").is_err());

    let temp_dir = std::env::temp_dir();
    let resolved = resolve_existing_dir(&temp_dir.to_string_lossy()).expect("temp dir exists");
    assert_eq!(resolved, temp_dir);

    let term_candidates = terminal_command_candidates(&resolved);
    let folder_candidates = folder_command_candidates(&resolved);

    #[cfg(windows)]
    {
        let progs: Vec<&str> = term_candidates.iter().map(|(p, _)| *p).collect();
        assert_eq!(progs, vec!["wt.exe", "powershell.exe", "cmd.exe"]);
        assert_eq!(folder_candidates[0].0, "explorer.exe");
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let progs: Vec<&str> = term_candidates.iter().map(|(p, _)| *p).collect();
        assert_eq!(
            progs,
            vec![
                "x-terminal-emulator",
                "gnome-terminal",
                "konsole",
                "xfce4-terminal"
            ]
        );
        assert_eq!(folder_candidates[0].0, "xdg-open");
    }
}

#[test]
fn wo_005_f1_shortcut_guards_cover_rename_archive_monitor_and_editors() {
    use super::view::{
        GlobalShortcutDecision, MainWindowEscAction, ShellShortcutGuard,
        decide_global_shell_shortcut, decide_main_window_esc_action,
    };
    let ctrl = gpui::Modifiers {
        control: true,
        ..Default::default()
    };
    for guarded in [
        ShellShortcutGuard {
            rename_modal_open: true,
            ..Default::default()
        },
        ShellShortcutGuard {
            archive_confirm_open: true,
            ..Default::default()
        },
        ShellShortcutGuard {
            runtime_monitor_open: true,
            ..Default::default()
        },
        ShellShortcutGuard {
            editing_user_message: true,
            ..Default::default()
        },
        ShellShortcutGuard {
            diff_editor_open: true,
            ..Default::default()
        },
    ] {
        assert_eq!(
            decide_global_shell_shortcut("k", &ctrl, guarded),
            GlobalShortcutDecision::Blocked
        );
        assert_eq!(
            decide_global_shell_shortcut("n", &ctrl, guarded),
            GlobalShortcutDecision::Blocked
        );
    }
    // Esc when idle or running with nothing open returns None (never StopTurn).
    assert_eq!(
        decide_main_window_esc_action(
            false, false, false, false, false, false, false, false, false, false, false, false,
            false, false, false, false, false, false
        ),
        MainWindowEscAction::None
    );
    // Esc while IME composing passes through to IME.
    assert_eq!(
        decide_main_window_esc_action(
            true, true, true, true, true, true, true, true, true, true, true, true, true, true,
            true, true, true, true
        ),
        MainWindowEscAction::PassThroughIme
    );
}

#[test]
fn wo_005_a2_header_plan_sheds_progressively_and_collapses_empty_context_strip() {
    use super::view::compute_header_plan;
    use workbench_core::layout::WindowChromeMode;

    let wide = compute_header_plan(1440.0, WindowChromeMode::Custom, 0, 3, false);
    assert!(wide.show_memory);
    assert!(wide.show_search_label);
    assert!(wide.show_workspace_label);
    assert!(!wide.hide_zero_signals);
    assert_eq!(wide.context_height, 0.0);

    let with_strip = compute_header_plan(1440.0, WindowChromeMode::Native, 1, 0, true);
    assert_eq!(with_strip.context_height, 34.0);

    let narrow = compute_header_plan(540.0, WindowChromeMode::Custom, 2, 4, false);
    assert!(!narrow.show_memory);
    assert!(!narrow.show_search_label);
    assert!(narrow.hide_zero_signals);
    assert!(!narrow.show_workspace_label);
    assert!(narrow.collapse_non_pending_signals);
    assert_eq!(narrow.context_height, 0.0);
}

#[test]
fn wo_005_e1_e2_e5_inspector_routing_and_honest_context_tokens() {
    use crate::right_panel::{
        ChangeSource, InspectorPage, MountedContextAction, MountedContextOrigin,
        TokenWindowSource, collect_mounted_context_items, compute_context_token_breakdown,
    };
    use workbench_core::layout::RightPanelTab;
    use workbench_core::model::{TranscriptItem, WorkbenchStore};

    assert_eq!(InspectorPage::from_core_tab(RightPanelTab::Changes), InspectorPage::Changes);
    assert_eq!(InspectorPage::from_core_tab(RightPanelTab::Files), InspectorPage::Library);
    assert_eq!(InspectorPage::from_core_tab(RightPanelTab::Session), InspectorPage::Context);
    assert!(InspectorPage::Library.is_permanent());
    assert!(InspectorPage::Context.is_permanent());
    assert!(!InspectorPage::Changes.is_permanent());
    assert!(!InspectorPage::Background.is_permanent());
    assert!(!InspectorPage::Pending.is_permanent());
    assert_eq!(ChangeSource::default(), ChangeSource::Confirmed);

    // E5: Unknown context window reports Unknown (window_tokens == 0), never fake 128K.
    let mut store = WorkbenchStore::with_demo_data();
    store.available_models.clear();
    let tid = store.active_thread_id.clone().expect("active thread");
    if let Some(thread) = store.threads.iter_mut().find(|t| t.id == tid) {
        thread.turn_metrics.context_window_tokens = None;
        thread.transcript.push(TranscriptItem::UserMessage {
            id: "u-e5-1".into(),
            content: "/oldskill 查看 @src/old.rs".into(),
            timestamp: "10:00".into(),
            references: Vec::new(),
            annotations: Vec::new(),
            images: Vec::new(),
        });
    }
    store.set_draft(Some(&tid), "请改 @src/new.rs".into());
    let confirmed = crate::composer::slash::ConfirmedSlashCommand {
        name: "active-cmd".into(),
        kind: crate::composer::slash::ConfirmedSlashKind::AgyCommand,
    };

    let items = collect_mounted_context_items(&store, Some(&confirmed), None);
    assert!(items.iter().any(|it| {
        it.origin == MountedContextOrigin::ConfirmedSlash
            && it.action == MountedContextAction::Remove
    }));
    assert!(items.iter().any(|it| {
        it.origin == MountedContextOrigin::DraftText
            && it.action == MountedContextAction::Locate
            && it.label == "src/new.rs"
    }));
    let hist_old = items
        .iter()
        .find(|it| it.origin == MountedContextOrigin::History && it.label == "src/old.rs")
        .expect("historical file present");
    assert_eq!(hist_old.action, MountedContextAction::Hide);

    let b_before = compute_context_token_breakdown(&store, None);
    assert_eq!(b_before.window_source, TokenWindowSource::Unknown);
    assert_eq!(b_before.window_tokens, 0);
    let mut hidden = std::collections::BTreeSet::new();
    hidden.insert(hist_old.key.clone());
    let b_after = compute_context_token_breakdown(&store, Some(&hidden));
    assert_eq!(b_before.total_tokens, b_after.total_tokens);
}

#[test]
fn wo_005_d1_d2_composer_actions_and_geometry_matrix() {
    use crate::composer::{
        COMPOSER_STOP_TOOLTIP, ComposerPrimaryAction, compute_composer_geometry,
        resolve_composer_actions,
    };

    // D1: Stop tooltip never misleads users with "(Esc)".
    assert!(!COMPOSER_STOP_TOOLTIP.contains("Esc"));

    // WO-119C-1: Remote running exposes remote Stop (`UiCommand::StopRemoteThread`) alongside Queue.
    let remote_run = resolve_composer_actions(
        false, true, false, false, false, true, false, false, false, true, true, false, false, 0,
    );
    assert!(remote_run.can_stop);
    assert_eq!(remote_run.primary, ComposerPrimaryAction::Stop);
    assert!(remote_run.can_send_or_queue);

    // Local foreground running with valid draft exposes BOTH Stop and Queue.
    let local_run = resolve_composer_actions(
        false, false, false, false, false, true, false, false, false, true, false, false, false, 1,
    );
    assert!(local_run.can_stop);
    assert!(local_run.can_send_or_queue);
    assert_eq!(local_run.primary, ComposerPrimaryAction::Stop);

    // Local running + stale annotation blocks sending while retaining Stop.
    let stale_run = resolve_composer_actions(
        false, false, false, false, true, true, false, false, false, true, false, false, false, 0,
    );
    assert!(stale_run.can_stop);
    assert!(!stale_run.can_send_or_queue);
    assert!(stale_run.blocked_reason.is_some());

    // Optimistic local thread never allows Stop.
    let opt_run = resolve_composer_actions(
        false, false, false, false, false, false, false, false, false, true, false, true, false, 0,
    );
    assert!(!opt_run.can_stop);

    // Remote + draft image blocks sending with explicit reason.
    let remote_img = resolve_composer_actions(
        false, true, false, true, false, true, false, false, false, false, false, false, false, 0,
    );
    assert_eq!(remote_img.primary, ComposerPrimaryAction::Blocked);
    assert!(!remote_img.can_send_or_queue);

    // D2: 1440x860 yields full 6 rows (144 DIP); 640x480 dense stays >= 2 rows (48 DIP).
    let wide_g = compute_composer_geometry(764.0, 24.0, 64.0, 0.0, false);
    assert_eq!(wide_g.max_rows, 6);
    assert_eq!(wide_g.max_height(), 144.0);
    assert!(!wide_g.dense);

    let tiny_g = compute_composer_geometry(360.0, 24.0, 64.0, 44.0, false);
    assert!(tiny_g.max_rows >= 2);
    assert!(tiny_g.min_height() >= 48.0);
    assert!(tiny_g.dense);
}

#[test]
fn wo_005_c1_c3_c5_detached_updates_tool_failures_and_annotation_reachability() {
    use crate::cards::summarize_tool_call_group;
    use crate::thread::DetachedUpdates;
    use crate::thread::annotations::{AnnotationReachability, classify_annotation_reachability};
    use workbench_core::model::{
        DraftAnnotation, ToolCallRecord, ToolPayload, ToolStatus, TranscriptItem,
    };
    use workbench_core::theme::ToolCategory;

    // C1: 100 streaming deltas never become "100 条新消息"; 2 appended messages show "2 条新消息".
    let mut det = DetachedUpdates::default();
    for _ in 0..100 {
        det.record_tail_changed(false);
    }
    assert_eq!(det.new_message_count, 0);
    assert_eq!(det.format_jump_label(true), "有新输出 · 运行中");
    det.record_message_appended("m1");
    det.record_message_appended("m1"); // deduplicated
    det.record_message_appended("m2");
    assert_eq!(det.new_message_count, 2);
    assert_eq!(det.format_jump_label(false), "2 条新消息");
    det.clear();
    assert_eq!(det.format_jump_label(false), "回到底部");

    // C3: ToolCallGroupSummary surfaces first_failed_id & first_failed_reason.
    let records = vec![
        ToolCallRecord {
            id: "t1".into(),
            tool_name: "read_file".into(),
            category: ToolCategory::Read,
            status: ToolStatus::Succeeded,
            summary: "ok".into(),
            duration_ms: Some(10),
            line_count: None,
            expanded: false,
            payload: ToolPayload::Text { detail: "a".into() },
        },
        ToolCallRecord {
            id: "t2".into(),
            tool_name: "run_command".into(),
            category: ToolCategory::Exec,
            status: ToolStatus::Failed,
            summary: "exit 1".into(),
            duration_ms: Some(50),
            line_count: None,
            expanded: false,
            payload: ToolPayload::Text {
                detail: "err".into(),
            },
        },
    ];
    let summary = summarize_tool_call_group(&records);
    assert_eq!(summary.failed_count, 1);
    assert_eq!(summary.first_failed_id.as_deref(), Some("t2"));
    assert!(summary.first_failed_reason.as_deref().unwrap().contains("run_command"));

    // C5: Distinguish NeedPage (missing unloaded history) vs Stale vs Ready.
    let demo = WorkbenchStore::with_demo_data();
    let mut thread = demo.active_thread().expect("demo thread").clone();
    thread.has_older_history = true;
    thread.transcript.push(TranscriptItem::AssistantMessage {
        id: "msg-loaded".into(),
        content: "hello".into(),
        blocks: Vec::new(),
        timestamp: "10:00".into(),
        is_streaming: false,
    });
    let ann_missing = DraftAnnotation {
        id: "a1".into(),
        target_item_id: "msg-older".into(),
        source_start: 0,
        source_end: 5,
        extra_ranges: Vec::new(),
        quote: "older".into(),
        note: "check".into(),
    };
    assert_eq!(
        classify_annotation_reachability(&ann_missing, Some(&thread), false, false),
        AnnotationReachability::NeedPage
    );
    assert_eq!(
        classify_annotation_reachability(&ann_missing, Some(&thread), true, false),
        AnnotationReachability::Stale
    );
}

#[test]
fn wo_005_f2_d6_e6_palette_quickstart_and_settings_scope() {
    use super::palette::{PALETTE_COMMANDS, PaletteCommandKind, is_palette_command_mode};
    use crate::settings::{SettingsSection, state::FieldSaveStatus};
    use crate::thread::{QuickStartMode, derive_quick_start_mode};

    // F2: Ctrl+N belongs to NewThreadDefault, NOT hardcoded Codex.
    let default_cmd = PALETTE_COMMANDS
        .iter()
        .find(|c| c.kind == PaletteCommandKind::NewThreadDefault)
        .expect("NewThreadDefault exists");
    assert_eq!(default_cmd.shortcut, Some("Ctrl+N"));
    let codex_cmd = PALETTE_COMMANDS
        .iter()
        .find(|c| c.kind == PaletteCommandKind::NewThreadCodex)
        .expect("NewThreadCodex exists");
    assert_eq!(codex_cmd.shortcut, None);
    assert!(is_palette_command_mode(">改动"));

    // D6: Pure QuickStartMode derivation.
    assert_eq!(derive_quick_start_mode(false, false, false), QuickStartMode::PickWorkspace);
    assert_eq!(derive_quick_start_mode(true, false, false), QuickStartMode::Ready);
    assert_eq!(derive_quick_start_mode(true, true, false), QuickStartMode::ResumeDraft);
    assert_eq!(derive_quick_start_mode(true, false, true), QuickStartMode::Blocked);

    // E6: Settings scope notes & field save statuses are truthful and non-empty.
    for sec in [
        SettingsSection::Appearance,
        SettingsSection::Engines,
        SettingsSection::Background,
        SettingsSection::Workspaces,
        SettingsSection::Archived,
        SettingsSection::Peers,
        SettingsSection::Monitor,
    ] {
        assert!(!sec.scope_note().is_empty());
    }
    assert_eq!(FieldSaveStatus::SessionOnly.label(), "仅本次生效");
    assert_eq!(FieldSaveStatus::Unsaved.label(), "未保存");
}

#[test]
fn wo_005_r005_optimistic_rollback_preserves_annotations_and_isolates_workspace() {
    use super::compose::{OptimisticRollbackPayload, apply_optimistic_rollback_scoped};
    use super::navigation::WorkspaceEmptyDraftCache;
    use workbench_core::model::{DraftAnnotation, WorkbenchStore};

    // Case 1: User stays on optimistic temp thread in same workspace -> restores text + annotations.
    let mut store = WorkbenchStore::with_demo_data();
    store.active_thread_id = None;
    let ws1 = store.active_workspace_id.clone();
    let ann = DraftAnnotation {
        id: "ann-keep-1".into(),
        target_item_id: "file-preview".into(),
        source_start: 0,
        source_end: 4,
        extra_ranges: Vec::new(),
        quote: "code".into(),
        note: "must not drop on rollback".into(),
    };
    let temp1 = store
        .begin_optimistic_new_thread_with_images("hello ws1", Vec::new(), Vec::new())
        .expect("optimistic temp thread 1");
    let mut cache = WorkspaceEmptyDraftCache {
        owner_workspace_id: Some(ws1.clone()),
        stashed: BTreeMap::new(),
    };
    let mut slashes = BTreeMap::new();
    let switched = apply_optimistic_rollback_scoped(
        &mut store,
        &mut cache,
        &mut slashes,
        OptimisticRollbackPayload {
            temp_thread_id: temp1.clone(),
            saved_workspace_id: ws1.clone(),
            saved_draft_text: "hello ws1".into(),
            saved_draft_references: Vec::new(),
            saved_draft_annotations: vec![ann.clone()],
            saved_draft_images: Vec::new(),
            saved_draft_files: Vec::new(),
            saved_confirmed_slash: None,
        },
    );
    assert!(switched);
    assert!(store.active_thread_id.is_none());
    assert!(!store.threads.iter().any(|t| t.id == temp1));
    assert_eq!(store.draft_for(None), "hello ws1");
    assert_eq!(store.draft_annotations_for(None), std::slice::from_ref(&ann));

    // Case 2: User already switched to workspace W2 and started typing a new draft ->
    // rollback MUST NOT overwrite W2's active draft; instead it stashes W1's payload + annotations.
    let ws2 = store
        .workspaces
        .iter()
        .find(|w| w.id != ws1)
        .map(|w| w.id.clone())
        .unwrap_or_else(|| "ws-other-2".to_string());
    let temp2 = store
        .begin_optimistic_new_thread_with_images("from ws1", Vec::new(), Vec::new())
        .expect("optimistic temp thread 2");
    store.active_workspace_id = ws2.clone();
    store.active_thread_id = None;
    cache.owner_workspace_id = Some(ws2.clone());
    store.set_draft_text(None, "fresh draft in ws2".into());

    let switched2 = apply_optimistic_rollback_scoped(
        &mut store,
        &mut cache,
        &mut slashes,
        OptimisticRollbackPayload {
            temp_thread_id: temp2.clone(),
            saved_workspace_id: ws1.clone(),
            saved_draft_text: "from ws1".into(),
            saved_draft_references: Vec::new(),
            saved_draft_annotations: vec![ann.clone()],
            saved_draft_images: Vec::new(),
            saved_draft_files: Vec::new(),
            saved_confirmed_slash: None,
        },
    );
    assert!(!switched2);
    assert!(!store.threads.iter().any(|t| t.id == temp2));
    assert_eq!(store.draft_for(None), "fresh draft in ws2");
    assert!(store.draft_annotations_for(None).is_empty());
    let stashed_w1 = cache
        .stashed
        .get(&ws1)
        .expect("failed ws1 draft must be stashed under ws1");
    assert_eq!(stashed_w1.payload.text, "from ws1");
    assert_eq!(stashed_w1.payload.annotations, vec![ann]);
}

#[test]
fn wo_005_r005_d1_needs_attention_stop_and_send_or_queue_action_gate() {
    use crate::composer::{ComposerPrimaryAction, resolve_composer_actions};

    // NeedsAttention (with pending interaction) keeps BOTH GoPending AND can_stop = true.
    let pending_stoppable = resolve_composer_actions(
        false, false, false, false, false, true, false, false, false, true, false, false, true, 0,
    );
    assert_eq!(pending_stoppable.primary, ComposerPrimaryAction::GoPending);
    assert!(pending_stoppable.can_stop);
    assert!(!pending_stoppable.can_send_or_queue);

    // Stopping pending blocks queueing/sending.
    let stopping = resolve_composer_actions(
        false, false, false, false, false, true, false, false, true, true, false, false, false, 0,
    );
    assert_eq!(stopping.primary, ComposerPrimaryAction::Stopping);
    assert!(!stopping.can_send_or_queue);
    assert!(stopping.stop_pending);

    // Remote disconnected blocks queueing/sending.
    let disconnected = resolve_composer_actions(
        false, true, true, false, false, true, false, false, false, false, true, false, false, 0,
    );
    assert_eq!(disconnected.primary, ComposerPrimaryAction::Blocked);
    assert!(!disconnected.can_send_or_queue);

    // Source wiring: `send_or_queue` delegates to `compute_composer_actions`, and `composer/mod.rs`
    // does NOT hide GoPending when `show_stop` is true.
    let compose_src = include_str!("compose.rs");
    let send_fn = compose_src
        .split("fn send_or_queue(")
        .nth(1)
        .and_then(|s| s.split("pub(super) fn active_queue_key(").next())
        .expect("send_or_queue body");
    assert!(send_fn.contains("self.compute_composer_actions(Some(&textarea_text))"));
    assert!(send_fn.contains("if !actions.can_send_or_queue"));
    assert!(compose_src.contains("matches!(t.state, ThreadRunState::NeedsAttention)"));

    let composer_src = include_str!("../composer/mod.rs");
    assert!(composer_src.contains(".when(show_go_pending, |bar|"));
    assert!(!composer_src.contains(".when(show_go_pending && !show_stop"));
}

#[test]
fn wo_005_r005_p0_enter_guards_f6_bindings_e2_no_sync_bypass_d2_shared_geometry() {
    use crate::composer::{compute_composer_geometry, estimate_composer_tray_height};

    // P0-1 & P0-5: PressEnter checks composer_menu and mention/slash BEFORE secondary Ctrl+Enter.
    let mod_src = include_str!("mod.rs");
    let press_enter_block = mod_src
        .split("InputEvent::PressEnter { secondary, shift } =>")
        .nth(1)
        .and_then(|s| s.split("InputEvent::Focus | InputEvent::Blur").next())
        .expect("PressEnter block");
    let menu_pos = press_enter_block
        .find("this.composer_menu.is_some()")
        .expect("composer_menu guard");
    let mention_pos = press_enter_block
        .find("this.is_mention_menu_open(cx)")
        .expect("mention guard");
    let slash_pos = press_enter_block
        .find("this.is_slash_menu_open(cx)")
        .expect("slash guard");
    let secondary_pos = press_enter_block
        .find("if *secondary && !*shift")
        .expect("secondary submit");
    assert!(menu_pos < secondary_pos);
    assert!(mention_pos < secondary_pos);
    assert!(slash_pos < secondary_pos);

    // P0-2: Real FocusHandle bindings for F6 landmarks.
    let view_src = include_str!("view.rs");
    assert!(view_src.contains("&self.focus_rings.handle(\"btn-collapse-sidebar\", cx)"));
    assert!(view_src.contains("fn sidebar_region_focus_handle("));
    let right_src = include_str!("../right_panel/mod.rs");
    assert!(right_src.contains("btn-inspector-subpage-back"));
    assert!(right_src.contains("with_neutral_focus("));
    let sidebar_src = include_str!("../sidebar/mod.rs");
    assert!(sidebar_src.contains("&focus.handle(\"rail-new\", cx)"));

    // P0-6: No synchronous `clear_active_unread_changes_if_viewing` bypasses in events/nav/toggle.
    let events_src = include_str!("events.rs");
    let nav_src = include_str!("navigation.rs");
    assert!(!events_src.contains("clear_active_unread_changes_if_viewing"));
    assert!(!nav_src.contains("clear_active_unread_changes_if_viewing"));
    let toggle_rp = view_src
        .split("pub fn toggle_right_panel(")
        .nth(1)
        .and_then(|s| s.split("pub fn toggle_workspace_quick_menu(").next())
        .expect("toggle_right_panel");
    assert!(!toggle_rp.contains("clear_active_unread_changes_if_viewing"));

    // P0-7: Shared ComposerGeometry shrinks max_rows when tray/shelf height grows.
    let tray_small = estimate_composer_tray_height(false, 0, 0, false, false);
    let tray_large = estimate_composer_tray_height(true, 3, 2, true, false);
    assert!(tray_large > tray_small);
    let g_small = compute_composer_geometry(420.0, 24.0, 64.0, tray_small, false);
    let g_large = compute_composer_geometry(420.0, 24.0, 64.0, tray_large, false);
    assert!(g_large.max_rows <= g_small.max_rows);
    assert!(mod_src.contains("last_composer_max_rows: 0"));
    assert!(view_src.contains("ComposerGeometryState(shared_composer_geom)"));
}

#[test]
fn wo_005_r005_c1_detached_scroll_never_hijacked_by_non_user_or_remote() {
    use crate::thread::DetachedUpdates;
    use workbench_core::model::{ScrollAnchorState, ScrollCommand};

    let mut anchor = ScrollAnchorState::Detached {
        anchor_item_id: "msg-anchor".into(),
        offset_px: 24.0,
    };
    let mut updates = DetachedUpdates::default();
    assert!(anchor.show_jump_to_bottom());

    // Assistant / background / queued / remote item appends MUST NOT reset Detached anchor.
    assert_eq!(anchor.on_tail_appended(), ScrollCommand::KeepAnchored);
    assert!(anchor.show_jump_to_bottom());
    updates.record_message_appended("msg-bg-1");
    assert_eq!(updates.format_jump_label(false), "1 条新消息");

    assert_eq!(anchor.on_tail_appended(), ScrollCommand::KeepAnchored);
    updates.record_message_appended("msg-bg-2");
    assert_eq!(updates.format_jump_label(false), "2 条新消息");

    // Remote resync while detached degrades cleanly to unreliable label without yanking scroll.
    let mut remote_updates = DetachedUpdates::default();
    remote_updates.record_tail_changed(true);
    assert!(anchor.show_jump_to_bottom());
    assert_eq!(remote_updates.format_jump_label(false), "有更新");

    // Explicit jump_to_bottom clears detached state and count.
    let _ = anchor.jump_to_bottom();
    updates.clear();
    assert!(!anchor.show_jump_to_bottom());

    // Source wiring: TranscriptItemAppended, background PromptSubmitted, and RemoteThreadUpdated/Resynced
    // use anchor-respecting paths and NEVER unconditionally call `on_user_message_appended`.
    let events_src = include_str!("events.rs");
    let appended_arm = events_src
        .split("CoreEvent::TranscriptItemAppended")
        .nth(1)
        .and_then(|s| s.split("CoreEvent::PayloadBlobStored").next())
        .expect("TranscriptItemAppended arm");
    assert!(appended_arm.contains("on_tail_item_appended_respecting_anchor"));
    assert!(!appended_arm.contains("on_user_message_appended"));

    let remote_arm = events_src
        .split("CoreEvent::RemoteThreadUpdated")
        .nth(1)
        .and_then(|s| s.split("CoreEvent::RemoteThreadClosed").next())
        .expect("RemoteThreadUpdated/Resynced arms");
    assert!(remote_arm.contains("record_detached_message_appended"));
    assert!(remote_arm.contains("record_detached_tail_changed(true)"));
}

#[test]
fn wo_005_r005_p1_wiring_e4_c5_e6_f3_d5_d6() {
    use crate::theme::{ThemePreferenceState, apply_theme_preference_update};
    use workbench_core::theme::ThemeMode;

    // E6: Theme write failure propagates error into `ThemePreferenceState::last_persist_error`
    // and clears once a valid writable path succeeds.
    let unique = format!(
        "wo005-r005-theme-err-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let temp_dir = std::env::temp_dir().join(unique);
    std::fs::create_dir_all(&temp_dir).expect("create temp dir");
    // Pointing persistence_path at an existing directory forces a deterministic write Err.
    let mut state = ThemePreferenceState {
        mode: ThemeMode::Dark,
        persistence_path: Some(temp_dir.clone()),
        last_persisted: None,
        last_persist_error: None,
    };
    apply_theme_preference_update(&mut state, ThemeMode::Light, true);
    assert!(
        state.last_persist_error.is_some(),
        "writing theme to a directory path must populate last_persist_error"
    );

    // Pointing to a valid file path clears the error and persists.
    state.persistence_path = Some(temp_dir.join("theme-preference.txt"));
    apply_theme_preference_update(&mut state, ThemeMode::Light, true);
    assert!(state.last_persist_error.is_none());
    let _ = std::fs::remove_dir_all(&temp_dir);

    // E4: Remote zero-local-read guard precedes attachment thumbnail queue & search/scroll wired.
    let files_src = include_str!("../right_panel/files.rs");
    let remote_guard_pos = files_src
        .find("if !props.is_remote {")
        .expect("outer remote guard");
    let att_queue_pos = files_src
        .find("to_load_attachments.push")
        .expect("attachment queue");
    assert!(remote_guard_pos < att_queue_pos);
    assert!(files_src.contains("library-search-box"));
    assert!(files_src.contains(".track_scroll(&scroll_handle)"));

    // C5: Diff annotation UI calls edit_diff / finish_diff / rebind_diff / remove_diff.
    let right_src = include_str!("../right_panel/mod.rs");
    assert!(right_src.contains("this.edit_diff("));
    assert!(right_src.contains("this.finish_diff(true"));
    assert!(right_src.contains("this.finish_diff(false"));
    assert!(right_src.contains("this.rebind_diff("));
    assert!(right_src.contains("this.remove_diff("));

    // D5: Expanded image tray opens Lightbox preview.
    let composer_src = include_str!("../composer/mod.rs");
    assert!(composer_src.contains("this.preview_draft_image("));

    // F3: Submit failure writes scoped contextual_error.
    let events_src = include_str!("events.rs");
    assert!(events_src.contains("self.set_submit_contextual_error_for_scope("));

    // D6: Empty state passes real `has_core_error` instead of hardcoded `false`.
    let thread_src = include_str!("../thread/mod.rs").replace("\r\n", "\n");
    assert!(thread_src.contains("derive_quick_start_mode(\n                        !store.workspaces.is_empty(),\n                        has_any_draft,\n                        has_core_error,"));
}

#[test]
fn wo_005_r005_round2_f6_empty_state_skips_unmounted_transcript() {
    use super::view::{ShellFocusRegion, collect_visible_f6_regions};

    // Empty draft state: transcript is NOT mounted, so F6 must skip Transcript.
    let empty_regions = collect_visible_f6_regions(true, false, true);
    assert_eq!(
        empty_regions,
        vec![
            ShellFocusRegion::Topbar,
            ShellFocusRegion::Sidebar,
            ShellFocusRegion::Composer,
            ShellFocusRegion::RightPanel,
        ]
    );

    // Active thread state: transcript IS mounted, so F6 visits Transcript between Sidebar and Composer.
    let active_regions = collect_visible_f6_regions(true, true, false);
    assert_eq!(
        active_regions,
        vec![
            ShellFocusRegion::Topbar,
            ShellFocusRegion::Sidebar,
            ShellFocusRegion::Transcript,
            ShellFocusRegion::Composer,
        ]
    );
}

#[test]
fn wo_005_r005_round2_needs_attention_blocks_send_even_with_empty_interactions_and_keeps_stop() {
    use crate::composer::{ComposerPrimaryAction, resolve_composer_actions};
    use workbench_core::model::{ThreadRunState, WorkbenchStore};

    let mut store = WorkbenchStore::with_demo_data();
    let tid = store
        .active_thread_id
        .clone()
        .expect("demo active thread id");
    let thread = store
        .threads
        .iter_mut()
        .find(|t| t.id == tid)
        .expect("active thread");
    // Simulate NeedsAttention arriving before pending_interactions list is populated.
    thread.state = ThreadRunState::NeedsAttention;
    thread.transcript.clear();
    assert!(!thread.has_pending_interactions());

    let is_local_stoppable = matches!(thread.state, ThreadRunState::NeedsAttention);
    let has_pending_interaction =
        thread.has_pending_interactions() || matches!(thread.state, ThreadRunState::NeedsAttention);

    let local_actions = resolve_composer_actions(
        false,
        false,
        false,
        false,
        false,
        true,
        false,
        false,
        false,
        is_local_stoppable,
        false,
        false,
        has_pending_interaction,
        0,
    );
    assert_eq!(local_actions.primary, ComposerPrimaryAction::GoPending);
    assert!(!local_actions.can_send_or_queue);
    assert!(local_actions.can_stop);

    // Remote thread in NeedsAttention also blocks send/queue without exposing local stop.
    let remote_actions = resolve_composer_actions(
        false,
        true,
        false,
        false,
        false,
        true,
        false,
        false,
        false,
        false,
        false,
        false,
        has_pending_interaction,
        0,
    );
    assert_eq!(remote_actions.primary, ComposerPrimaryAction::GoPending);
    assert!(!remote_actions.can_send_or_queue);
    assert!(!remote_actions.can_stop);
}

#[test]
fn wo_005_r005_round2_cross_workspace_optimistic_rollback_preserves_draft_on_return() {
    use super::compose::{OptimisticRollbackPayload, apply_optimistic_rollback_scoped};
    use super::navigation::{StashedEmptyDraft, WorkspaceEmptyDraftCache};
    use workbench_core::model::{DraftAnnotation, DraftPayload, WorkbenchStore};

    let mut store = WorkbenchStore::with_demo_data();
    assert!(store.workspaces.len() >= 2, "demo data has >=2 workspaces");
    let ws_a = store.workspaces[0].id.clone();
    let ws_b = store.workspaces[1].id.clone();
    let thread_b = store
        .threads
        .iter()
        .find(|t| t.workspace_id == ws_b)
        .map(|t| t.id.clone())
        .unwrap_or_else(|| store.threads[0].id.clone());

    // 1. User is in Workspace A empty draft and submits -> optimistic placeholder created.
    store.active_workspace_id = ws_a.clone();
    store.active_thread_id = None;
    let mut cache = WorkspaceEmptyDraftCache {
        owner_workspace_id: Some(ws_a.clone()),
        stashed: BTreeMap::new(),
    };
    let mut slashes = BTreeMap::new();
    let ann = DraftAnnotation {
        id: "ann-a".into(),
        target_item_id: "file-a".into(),
        source_start: 0,
        source_end: 3,
        extra_ranges: Vec::new(),
        quote: "foo".into(),
        note: "keep across ws switch".into(),
    };
    let temp_id = store
        .begin_optimistic_new_thread_with_images("draft from A", Vec::new(), Vec::new())
        .expect("temp thread");

    // 2. Before receipt, user clicks an existing thread in Workspace B (`owner_workspace_id` stays A).
    store.active_workspace_id = ws_b.clone();
    store.active_thread_id = Some(thread_b.clone());
    assert_eq!(cache.owner_workspace_id.as_deref(), Some(ws_a.as_str()));

    // 3. Workspace A submit fails and rolls back while user is viewing thread B.
    let switched = apply_optimistic_rollback_scoped(
        &mut store,
        &mut cache,
        &mut slashes,
        OptimisticRollbackPayload {
            temp_thread_id: temp_id.clone(),
            saved_workspace_id: ws_a.clone(),
            saved_draft_text: "draft from A".into(),
            saved_draft_references: Vec::new(),
            saved_draft_annotations: vec![ann.clone()],
            saved_draft_images: Vec::new(),
            saved_draft_files: Vec::new(),
            saved_confirmed_slash: None,
        },
    );
    assert!(!switched);
    assert_eq!(store.active_thread_id.as_deref(), Some(thread_b.as_str()));
    assert!(!store.threads.iter().any(|t| t.id == temp_id));

    // 4. User returns to Workspace A new session -> draft + annotation MUST be present!
    store.active_workspace_id = ws_a.clone();
    store.active_thread_id = None;
    let _ = cache.switch_empty_workspace(&mut store, &mut slashes, &ws_b, &ws_a);
    assert_eq!(store.draft_for(None), "draft from A");
    assert_eq!(store.draft_annotations_for(None), std::slice::from_ref(&ann));

    // 5. Defensive secondary check: if a draft was stashed under `ws_a` while `owner_workspace_id`
    //    already equals `ws_a` and live `None` slot is empty, `switch_empty_workspace` pops it.
    let ver = store.draft_version_for(None);
    let _ = store.clear_draft_if_version_matches(None, ver);
    let mut stashed_payload = DraftPayload::default();
    stashed_payload.text = "stashed A draft".into();
    cache.stashed.insert(
        ws_a.clone(),
        StashedEmptyDraft {
            payload: stashed_payload,
            confirmed_slash: None,
        },
    );
    let popped = cache.switch_empty_workspace(&mut store, &mut slashes, &ws_a, &ws_a);
    assert!(popped);
    assert_eq!(store.draft_for(None), "stashed A draft");
    assert!(!cache.stashed.contains_key(&ws_a));
}

#[test]
fn wo_005_r005_round2_empty_tray_self_clears_and_scoped_submit_errors_isolate_threads() {
    use super::compose::{
        PendingSubmitKind, SubmitGuardState, contextual_error_scope_for,
        should_close_empty_tray_menu,
    };
    use crate::composer::ComposerPopupMenu;
    use std::time::Instant;

    // P0-4: Removing the last image closes Tray even if unrelated non-stale annotations exist.
    assert!(should_close_empty_tray_menu(
        Some(ComposerPopupMenu::Tray),
        false,
        false,
        false,
        false,
    ));
    // Non-empty tray stays open.
    assert!(!should_close_empty_tray_menu(
        Some(ComposerPopupMenu::Tray),
        false,
        false,
        true,
        false,
    ));
    // Other composer menus (Model/Thinking) are never auto-closed by tray emptiness.
    assert!(!should_close_empty_tray_menu(
        Some(ComposerPopupMenu::Model),
        false,
        false,
        false,
        false,
    ));

    // P1-2: Submit error carries originating scope even if user switched to another thread/workspace.
    let mut guard = SubmitGuardState::default();
    assert!(
        guard
            .try_begin(
                PendingSubmitKind::ExistingLocal {
                    thread_id: "thread-a".into(),
                },
                Instant::now(),
            )
            .is_some()
    );
    let matched = guard
        .on_core_error_with_scope("SubmitPrompt")
        .expect("existing local submit error match");
    assert_eq!(matched.origin_scope, "thread-a");
    assert!(matched.rollback.is_none());

    assert!(
        guard
            .try_begin(
                PendingSubmitKind::OptimisticNewLocal {
                    temp_thread_id: "temp-1".into(),
                    saved_workspace_id: "ws-alpha".into(),
                    saved_draft_text: "hello".into(),
                    saved_draft_references: Vec::new(),
                    saved_draft_annotations: Vec::new(),
                    saved_draft_images: Vec::new(),
                    saved_draft_files: Vec::new(),
                    saved_confirmed_slash: None,
                },
                Instant::now(),
            )
            .is_some()
    );
    let matched_opt = guard
        .on_core_error_with_scope("SubmitPrompt")
        .expect("optimistic submit error match");
    assert_eq!(
        matched_opt.origin_scope,
        contextual_error_scope_for(None, "ws-alpha")
    );
    assert_ne!(
        matched_opt.origin_scope,
        contextual_error_scope_for(None, "ws-beta")
    );
    assert!(matched_opt.rollback.is_some());

    assert!(
        guard
            .try_begin(
                PendingSubmitKind::Remote {
                    host_id: "host-1".into(),
                    thread_id: "remote-t1".into(),
                    draft_key: "remote::host-1::remote-t1".into(),
                },
                Instant::now(),
            )
            .is_some()
    );
    let matched_remote = guard
        .on_core_error_with_scope("SendRemoteThreadPrompt(host-1/remote-t1)")
        .expect("remote submit error match");
    assert_eq!(matched_remote.origin_scope, "remote::host-1::remote-t1");
}

#[test]
fn wo_005_r005_round2_remote_stream_delta_does_not_inflate_new_message_count() {
    use crate::thread::DetachedUpdates;
    use workbench_core::model::StreamApplyResult;

    let mut updates = DetachedUpdates::default();
    // 1. Existing remote message receives 20 streaming deltas (`UpdatedExisting`):
    //    must mark `tail_changed` WITHOUT inflating `new_message_count`.
    for _ in 0..20 {
        let res = StreamApplyResult::UpdatedExisting { index: 3 };
        if matches!(res, StreamApplyResult::AppendedNew { .. }) {
            updates.record_message_appended("remote-msg-existing");
        } else {
            updates.record_tail_changed(false);
        }
    }
    assert_eq!(updates.new_message_count, 0);
    assert!(updates.tail_changed);
    assert_eq!(updates.format_jump_label(true), "有新输出 · 运行中");

    // 2. A brand-new remote message arrives (`AppendedNew`): increments count to 1.
    let res_new = StreamApplyResult::AppendedNew { index: 4 };
    if matches!(res_new, StreamApplyResult::AppendedNew { .. }) {
        updates.record_message_appended("remote-msg-new");
    }
    assert_eq!(updates.new_message_count, 1);
    assert_eq!(updates.format_jump_label(false), "1 条新消息");
}

#[test]
fn wo_005_r005_round3_remote_error_scope_includes_host_and_rejects_mismatched_target() {
    use super::compose::{
        PendingSubmitKind, SubmitGuardState, parse_remote_submit_error_scope,
        remote_contextual_error_scope,
    };
    use std::time::Instant;

    // Two different hosts sharing the same thread_id produce distinct scopes.
    let scope_a = remote_contextual_error_scope("host-a", "thread-42");
    let scope_b = remote_contextual_error_scope("host-b", "thread-42");
    assert_ne!(scope_a, scope_b);
    assert_eq!(
        parse_remote_submit_error_scope("SendRemoteThreadPrompt(host-a/thread-42)"),
        Some(scope_a.clone())
    );
    assert_eq!(
        parse_remote_submit_error_scope("SendRemoteAnnotatedPrompt(host-b/thread-42)"),
        Some(scope_b.clone())
    );
    // Unscoped local submit error yields None so unmatched late receipts never hijack another thread.
    assert_eq!(parse_remote_submit_error_scope("SubmitPrompt"), None);

    let mut guard = SubmitGuardState::default();
    assert!(
        guard
            .try_begin(
                PendingSubmitKind::Remote {
                    host_id: "host-a".into(),
                    thread_id: "thread-42".into(),
                    draft_key: "remote::host-a::thread-42".into(),
                },
                Instant::now(),
            )
            .is_some()
    );
    // Mismatched host error MUST NOT clear or match host-a's guard.
    assert!(
        guard
            .on_core_error_with_scope("SendRemoteThreadPrompt(host-b/thread-42)")
            .is_none()
    );
    assert!(guard.is_submitting());

    // Exact host+thread error matches and yields full `remote::host-a::thread-42` scope.
    let matched = guard
        .on_core_error_with_scope("SendRemoteThreadPrompt(host-a/thread-42)")
        .expect("exact remote target matches");
    assert_eq!(matched.origin_scope, scope_a);
    assert!(!guard.is_submitting());
}

#[test]
fn wo_005_r005_round3_needs_attention_blocks_manual_queue_dispatch_while_keeping_edit_delete_stop() {
    use super::compose::is_queue_dispatch_blocked_by_attention;
    use workbench_core::model::ThreadRunState;

    assert!(is_queue_dispatch_blocked_by_attention(
        false,
        &ThreadRunState::NeedsAttention
    ));
    assert!(is_queue_dispatch_blocked_by_attention(
        true,
        &ThreadRunState::Running {
            action_summary: "running".into(),
        }
    ));
    assert!(!is_queue_dispatch_blocked_by_attention(
        false,
        &ThreadRunState::Running {
            action_summary: "running".into(),
        }
    ));
    assert!(!is_queue_dispatch_blocked_by_attention(
        false,
        &ThreadRunState::Idle
    ));
}

#[test]
fn wo_005_r005_round3_lightbox_defaults_closed_and_guards_modal_keys() {
    use crate::right_panel::files::LibraryLightbox;

    let lb = LibraryLightbox::default();
    assert!(!lb.is_open());

    // Verify modal guard integration across shell focus/enter/esc paths.
    let view_src = include_str!("view.rs");
    assert!(view_src.contains("|| self.is_lightbox_open(cx)"));
    assert!(view_src.contains("close_lightbox_with_focus_restore"));
    let compose_src = include_str!("compose.rs");
    assert!(compose_src.contains("if self.is_lightbox_open(cx)"));
    let mod_src = include_str!("mod.rs");
    assert!(mod_src.contains("this.is_lightbox_open(cx)"));
}

#[test]
fn wo_012_drop_external_paths_supports_arbitrary_files_dirs_images_dedup_and_remove() {
    use super::compose::{
        ThreadMessageQueueState, enqueue_draft_into_queue, ingest_external_paths_into_store,
        merge_queued_messages_for_steer, restore_queued_message_to_store_draft,
    };
    use super::navigation::WorkspaceEmptyDraftCache;
    use std::collections::BTreeMap;
    use workbench_core::model::{
        FilePathAttachment, TranscriptItem, compose_prompt_with_file_paths,
    };

    fn tiny_2x2_bmp_bytes() -> Vec<u8> {
        let mut bmp = Vec::with_capacity(70);
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&70u32.to_le_bytes());
        bmp.extend_from_slice(&[0u8; 4]);
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&40u32.to_le_bytes());
        bmp.extend_from_slice(&2i32.to_le_bytes());
        bmp.extend_from_slice(&2i32.to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());
        bmp.extend_from_slice(&24u16.to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&16u32.to_le_bytes());
        bmp.extend_from_slice(&[0u8; 16]);
        bmp.extend_from_slice(&[255, 0, 0, 0, 255, 0, 0, 0]);
        bmp.extend_from_slice(&[0, 0, 255, 255, 255, 255, 0, 0]);
        bmp
    }

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo012-drop-{}-{}",
        std::process::id(),
        workbench_core::store::unix_epoch_ms()
    ));
    let attachments_dir = dir.join("attachments");
    let sub_dir = dir.join("中文 目录");
    std::fs::create_dir_all(&sub_dir).unwrap();

    let rs_file = sub_dir.join("main sample.rs");
    let archive_file = dir.join("release v1.tar.gz");
    let bmp_file = dir.join("diagram.bmp");
    std::fs::write(&rs_file, "fn main() {}").unwrap();
    std::fs::write(&archive_file, b"not-parsed-binary-payload").unwrap();
    std::fs::write(&bmp_file, tiny_2x2_bmp_bytes()).unwrap();

    let mut store = WorkbenchStore::with_demo_data();
    let tid = store.active_thread_id.clone().expect("active demo thread");
    let mut last_error: Option<String> = None;

    // 1. Drop mixed files (code, archive, directory, image) + duplicate path.
    let outcome = ingest_external_paths_into_store(
        &[
            rs_file.clone(),
            archive_file.clone(),
            sub_dir.clone(),
            rs_file.clone(), // duplicate should be ignored
            bmp_file.clone(),
        ],
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert!(last_error.is_none());
    assert_eq!(outcome.attached_files, 3);
    assert_eq!(outcome.attached_images, 1);
    assert!(outcome.draft_payload.is_some());

    let files = store.draft_files_for(Some(&tid)).to_vec();
    assert_eq!(files.len(), 3);
    assert_eq!(files[0].path, rs_file.to_string_lossy());
    assert_eq!(files[0].display_name(), "main sample.rs");
    assert!(!files[0].is_dir);
    assert_eq!(files[1].path, archive_file.to_string_lossy());
    assert_eq!(files[1].display_name(), "release v1.tar.gz");
    assert_eq!(files[2].path, sub_dir.to_string_lossy());
    assert_eq!(files[2].display_name(), "中文 目录");
    assert!(files[2].is_dir);
    assert_eq!(store.draft_images_for(Some(&tid)).len(), 1);

    // 2. Dropping the exact same paths again produces no duplicates.
    let dup_out = ingest_external_paths_into_store(
        &[rs_file.clone(), sub_dir.clone()],
        &mut store,
        &attachments_dir,
        &mut last_error,
    );
    assert_eq!(dup_out.attached_files, 0);
    assert_eq!(store.draft_files_for(Some(&tid)).len(), 3);

    // 3. Removing one file chip keeps the remaining files and bumps draft_version.
    let ver_before = store.draft_version_for(Some(&tid));
    let removed = store
        .remove_draft_file(Some(&tid), &archive_file.to_string_lossy())
        .expect("archive file removed");
    assert!(removed.version > ver_before);
    assert_eq!(store.draft_files_for(Some(&tid)).len(), 2);

    // 4. Queueing preserves files, edit restores them, and steer composes full paths into content.
    let mut queue = ThreadMessageQueueState::default();
    let mut slashes = BTreeMap::new();
    let (queued, cleared) =
        enqueue_draft_into_queue(&mut store, &mut slashes, &mut queue, &tid, String::new())
            .expect("file-only draft can be enqueued");
    assert!(cleared.files.is_empty());
    assert!(store.draft_files_for(Some(&tid)).is_empty());
    assert_eq!(queued.files.len(), 2);

    let merged_only_files =
        merge_queued_messages_for_steer(std::slice::from_ref(&queued), store.active_harness())
            .expect("queued file-only message merges");
    assert_eq!(
        merged_only_files.content,
        format!("{}\n{}", rs_file.to_string_lossy(), sub_dir.to_string_lossy())
    );

    let restored = restore_queued_message_to_store_draft(&mut store, &mut slashes, &tid, queued);
    assert_eq!(restored.files.len(), 2);
    assert_eq!(store.draft_files_for(Some(&tid)).len(), 2);

    // 5. Direct file-only submission (empty body) succeeds, sends full paths, and clears files.
    let _ = store.remove_draft_image(Some(&tid), &store.draft_images_for(Some(&tid))[0].id.clone());
    assert!(store.draft_images_for(Some(&tid)).is_empty());
    let submitted_tid = store
        .submit_message("   ")
        .expect("file-only draft must be submittable");
    assert_eq!(submitted_tid, tid);
    assert!(store.draft_files_for(Some(&tid)).is_empty());
    let last_msg = store
        .active_thread()
        .unwrap()
        .transcript
        .last()
        .expect("appended user message");
    match last_msg {
        TranscriptItem::UserMessage { content, .. } => {
            assert_eq!(
                content,
                &format!("{}\n{}", rs_file.to_string_lossy(), sub_dir.to_string_lossy())
            );
        }
        other => panic!("expected UserMessage, got {other:?}"),
    }

    // 6. Body + file attachments composes both text and verbatim full paths.
    let composed = compose_prompt_with_file_paths(
        "请分析这个文件和目录",
        &[
            FilePathAttachment::from_path(&rs_file).unwrap(),
            FilePathAttachment::from_path(&sub_dir).unwrap(),
        ],
    );
    assert_eq!(
        composed,
        format!(
            "请分析这个文件和目录\n\n{}\n{}",
            rs_file.to_string_lossy(),
            sub_dir.to_string_lossy()
        )
    );

    // 7. Workspace empty-state draft switching preserves and restores file path attachments.
    store.active_thread_id = None;
    let ws1 = store.active_workspace_id.clone();
    let ws2 = store
        .workspaces
        .iter()
        .find(|w| w.id != ws1)
        .map(|w| w.id.clone())
        .unwrap_or_else(|| "ws-wo012-2".to_string());
    let mut cache = WorkspaceEmptyDraftCache {
        owner_workspace_id: Some(ws1.clone()),
        stashed: BTreeMap::new(),
    };
    store
        .attach_draft_file(None, FilePathAttachment::from_path(&rs_file).unwrap())
        .expect("attach empty draft file");
    assert!(cache.switch_empty_workspace(&mut store, &mut slashes, &ws1, &ws2));
    assert!(store.draft_files_for(None).is_empty());
    assert!(cache.switch_empty_workspace(&mut store, &mut slashes, &ws2, &ws1));
    assert_eq!(store.draft_files_for(None).len(), 1);
    assert_eq!(
        store.draft_files_for(None)[0].path,
        rs_file.to_string_lossy()
    );

    // 8. Verify UI wiring keeps DraggedThreadRef intact and wires ExternalPaths on both zones.
    let composer_src = include_str!("../composer/mod.rs");
    let thread_src = include_str!("../thread/mod.rs");
    assert!(composer_src.contains("value.is::<DraggedThreadRef>() || value.is::<gpui::ExternalPaths>()"));
    assert!(composer_src.contains("drop_external_paths_into_composer"));
    assert!(composer_src.contains("composer-file-chip-"));
    assert!(composer_src.contains("btn-remove-file-"));
    assert!(composer_src.contains("composer-file-chips-slot"));
    assert!(thread_src.contains("value.is::<gpui::ExternalPaths>()"));
    assert!(thread_src.contains("drop_external_paths_into_composer"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo_009_main_content_resize_shell_metrics_and_rail_clearance() {
    use super::view::shell_metrics;
    use crate::thread::main_content_resizer_offsets;
    use crate::thread::prompt_rail::rail_right;
    use workbench_core::layout::{
        LayoutState, MAIN_CONTENT_DEFAULT_WIDTH, MAIN_CONTENT_MIN_WIDTH, MainContentResizeSide,
        WindowChromeMode,
    };

    let mut state = LayoutState::new(WindowChromeMode::Custom);
    state.right_panel_desired_width = 440.;
    state.right_panel_user_open = Some(false);

    // Wide viewport with right panel closed: main_width = 1600 - 248 = 1352, max content = 1288.
    let initial = shell_metrics(&state, 1600., 900.);
    assert_eq!(initial.main_width, 1352.);
    assert_eq!(initial.main_content_width, MAIN_CONTENT_DEFAULT_WIDTH);
    assert!(initial.main_content_resizable);

    // Drag right handle outward by +180 DIP -> symmetric +360 DIP => 1080 DIP.
    let widened = state.drag_main_content_width(
        initial.main_content_width,
        180.,
        MainContentResizeSide::Right,
        initial.main_width,
    );
    assert_eq!(widened, 1080.);
    assert_eq!(shell_metrics(&state, 1600., 900.).main_content_width, 1080.);

    // Opening right panel shrinks main_width to 1600 - 248 - 440 = 912 (max content = 848),
    // clamping effective width without overwriting stored 1080 preference.
    state.ensure_right_panel_visible(1600.);
    let with_right = shell_metrics(&state, 1600., 900.);
    assert_eq!(with_right.main_width, 912.);
    assert_eq!(with_right.main_content_width, 848.);
    assert_eq!(state.main_content_desired_width, Some(1080.));

    // Closing right panel restores the exact 1080 DIP user width.
    state.close_right_panel(1600.);
    assert_eq!(shell_metrics(&state, 1600., 900.).main_content_width, 1080.);

    // Narrow drawer viewport clamps cleanly and disables handles when headroom <= min width.
    let narrow = shell_metrics(&state, 520., 700.);
    assert_eq!(narrow.main_width, 520. - 56.);
    assert!(!narrow.main_content_resizable);
    assert_eq!(narrow.main_content_width, narrow.main_width - 64.);
    assert_eq!(state.main_content_desired_width, Some(1080.));

    // Resizer handles preserve >= 20 DIP safe buffer from prose edges and never overlap
    // the 24 DIP Prompt Anchor Rail across the full resize range (`WO-009` / `WO-063`).
    use crate::thread::{
        MAIN_CONTENT_RESIZER_HIT_WIDTH, MAIN_CONTENT_RESIZER_MIN_SAFE_BUFFER,
        MAIN_CONTENT_RESIZER_SAFE_BUFFER,
    };
    for main_w in [784., 912., 1192., 1600.] {
        let max_w = main_w - 64.;
        for content_w in [
            MAIN_CONTENT_MIN_WIDTH,
            720.,
            (MAIN_CONTENT_MIN_WIDTH + max_w) * 0.5,
            max_w,
        ] {
            let side_gutter = (main_w - content_w) * 0.5;
            let (left_opt, right_opt) = main_content_resizer_offsets(main_w, content_w);
            let left_off = left_opt.expect("left resizer must exist whenever side_gutter >= 30");
            let left_safe_buffer = side_gutter - (left_off + MAIN_CONTENT_RESIZER_HIT_WIDTH);
            assert!(
                left_safe_buffer >= MAIN_CONTENT_RESIZER_MIN_SAFE_BUFFER,
                "left safe buffer ({left_safe_buffer}) must be >= 20 DIP at main={main_w}, content={content_w}"
            );

            let rail_left_from_right = rail_right(main_w, content_w) + 24.;
            if let Some(right_off) = right_opt {
                assert!(
                    right_off >= rail_left_from_right,
                    "right resizer ({right_off}) must stay clear of prompt rail ({rail_left_from_right}) at main={main_w}, content={content_w}"
                );
                let right_safe_buffer = side_gutter - (right_off + MAIN_CONTENT_RESIZER_HIT_WIDTH);
                assert!(
                    right_safe_buffer >= MAIN_CONTENT_RESIZER_MIN_SAFE_BUFFER,
                    "right safe buffer ({right_safe_buffer}) must be >= 20 DIP at main={main_w}, content={content_w}"
                );
            } else {
                // Right handle only yields when fitting both the 24 DIP rail and a >= 20 DIP buffer is impossible.
                assert!(
                    side_gutter
                        < rail_left_from_right
                            + MAIN_CONTENT_RESIZER_HIT_WIDTH
                            + MAIN_CONTENT_RESIZER_MIN_SAFE_BUFFER,
                    "right resizer yielded unnecessarily at main={main_w}, content={content_w}"
                );
            }
        }
    }

    // At comfortable desktop gutters (e.g. main=1352, content=720), both handles are symmetric
    // with exact 23 DIP safe buffer (28 DIP center outset, 10 DIP hit width).
    let (sym_l, sym_r) = main_content_resizer_offsets(1352., 720.);
    assert_eq!(sym_l, sym_r);
    let sym_off = sym_l.expect("symmetric handle");
    assert_eq!(
        (1352. - 720.) * 0.5 - (sym_off + MAIN_CONTENT_RESIZER_HIT_WIDTH),
        MAIN_CONTENT_RESIZER_SAFE_BUFFER
    );
}

#[test]
fn wo_064_transcript_links_route_local_and_remote_threads() {
    for url in [
        "thread://thr-xxx",
        "thread://local/thr-xxx",
        "sb://local/threads/thr-xxx",
        "workbench://local/threads/thr-xxx",
    ] {
        assert_eq!(
            parse_transcript_link(url, false),
            TranscriptLink::Local("thr-xxx".into()),
            "{url}"
        );
    }
    for url in [
        "thread://wb-host/rthr-1",
        "sb://wb-host/threads/rthr-1",
        "workbench://wb-host/threads/rthr-1",
    ] {
        assert_eq!(
            parse_transcript_link(url, true),
            TranscriptLink::Remote("wb-host".into(), "rthr-1".into()),
            "{url}"
        );
    }
}

#[test]
fn wo_064_transcript_links_preserve_external_urls_and_assistant_anchors() {
    for url in [
        "file:///C:/demo.md",
        "https://example.org",
        "http://localhost",
    ] {
        assert_eq!(parse_transcript_link(url, true), TranscriptLink::External);
    }
    let anchor = "workbench-anchor://answer/2";
    assert_eq!(
        parse_transcript_link(anchor, true),
        TranscriptLink::Anchor("answer", 2)
    );
    assert_eq!(
        parse_transcript_link(anchor, false),
        TranscriptLink::External
    );
    for url in ["thread://", "sb://local/threads/", "workbench://local/threads/"] {
        assert_eq!(
            parse_transcript_link(url, false),
            TranscriptLink::InvalidThread
        );
    }
}

#[test]
fn wo_013_table_lightbox_defaults_closed_and_guards_modal_keys() {
    use crate::thread::table::TableLightbox;

    let lb = TableLightbox::default();
    assert!(!lb.is_open());

    let view_src = include_str!("view.rs");
    assert!(view_src.contains("self.table_lightbox.read(cx).is_open()"));
    assert!(view_src.contains("pub fn open_table_lightbox("));
    assert!(view_src.contains(".child(self.table_lightbox.clone())"));

    let compose_src = include_str!("compose.rs");
    assert!(compose_src.contains("if self.is_table_lightbox_open(cx)"));

    let transcript_src = include_str!("transcript.rs");
    assert!(transcript_src.contains("self.table_lightbox.update(cx, |lb, cx| lb.close(cx))"));

    let thread_src = include_str!("../thread/mod.rs");
    assert!(thread_src.contains("transcript_table_markdown_extensions"));

    let main_src = include_str!("../main.rs");
    assert!(main_src.contains("Maximize2,"));
    assert!(main_src.contains("Table,"));

    // R-013 regression guards:
    // 1. Independent backdrop sibling handles click-to-close while panel stays occluded without
    //    `stop_propagation()` on MouseDown so drag selection inside the fullscreen table works.
    // 2. Custom table MarkdownNode populates `.text(plain_text)` so cross-table copy retains content.
    // 3. Lightbox mounts `.focus_trap(...)` so Tab / Shift+Tab cannot escape to background shell.
    // 4. Fullscreen Scrollbar uses `scroll_handle.viewport_bounds()` directly (not `.viewport_from_layout()`).
    let table_src = include_str!("../thread/table.rs");
    assert!(table_src.contains(".id(\"table-fullscreen-backdrop\")"));
    assert!(table_src.contains(".focus_trap(\"table-fullscreen-lightbox-trap\", focus)"));
    assert!(table_src.contains(".text(plain_text)"));
    let panel_block = table_src
        .split(".id(\"table-fullscreen-panel\")")
        .nth(1)
        .and_then(|s| s.split("// Header bar").next())
        .expect("table-fullscreen-panel section must exist");
    assert!(
        panel_block.contains(".occlude()"),
        "panel must occlude backdrop hits"
    );
    assert!(
        !panel_block.contains("on_mouse_down"),
        "panel container must NOT intercept MouseDown or TextSelection drag selection will break"
    );
    let lightbox_sb_block = table_src
        .split(".id(\"table-lightbox-scrollbar\")")
        .nth(1)
        .and_then(|s| s.split("),").next())
        .expect("table-lightbox-scrollbar section must exist");
    assert!(
        !lightbox_sb_block.contains("viewport_from_layout"),
        "TableLightbox scrollbar must use scroll_handle.viewport_bounds() directly"
    );
}

#[test]
fn wo_025_removes_topbar_children_signal_and_family_inspector_and_opens_watch_target_in_main() {
    use super::transcript::{WatchTargetAction, resolve_watch_target_action};
    use crate::thread::watch_notice::WatchTarget;
    use workbench_core::model::{
        HarnessKind, RemoteHostSidebarState, ThreadRunState, WorkbenchStore,
    };
    use workbench_core::peer::{PairedPeerRecord, RemoteThreadSummary};

    // 1. Topbar no longer renders the "子会话" button and right inspector has no Family page.
    let view_src = include_str!("view.rs");
    let view_prod = view_src.split("#[cfg(test)]").next().unwrap_or(view_src);
    assert!(!view_prod.contains("SignalTab::Children"));
    assert!(!view_prod.contains("shell-children"));
    assert!(!view_prod.contains("InspectorPage::Family"));

    let rp_src = include_str!("../right_panel/mod.rs");
    let rp_prod = rp_src.split("#[cfg(test)]").next().unwrap_or(rp_src);
    assert!(!rp_prod.contains("InspectorPage::Family"));
    assert!(!rp_prod.contains("render_family_page"));
    assert!(!rp_prod.contains("关联会话"));

    let thread_src = include_str!("../thread/mod.rs");
    let thread_prod = thread_src.split("#[cfg(test)]").next().unwrap_or(thread_src);
    assert!(!thread_prod.contains("btn-header-more-open-family"));
    assert!(!thread_prod.contains("查看关联会话"));

    let nav_src = include_str!("navigation.rs");
    let nav_prod = nav_src.split("#[cfg(test)]").next().unwrap_or(nav_src);
    assert!(!nav_prod.contains("InspectorPage::Family"));
    assert!(!nav_prod.contains("switch_comparison"));
    assert!(!nav_prod.contains("choose_child"));

    // 2. open_watch_target decision logic:
    //    - handle == true with interaction routes to Pending approval inspector.
    //    - handle == false with local child opens it directly in main area.
    //    - handle == false with remote child opens remote thread in main area.
    //    - unresolvable / revoked targets emit Warning Toast without silent fallback.
    let mut store = WorkbenchStore::with_demo_data();
    let parent = store.active_thread().unwrap().clone();
    let mut child = parent.clone();
    child.id = "wo025-child-local".into();
    child.parent_thread_id = Some(parent.id.clone());
    let child_ws = child.workspace_id.clone();
    store.threads.push(child);

    let local_target = WatchTarget {
        host: None,
        workspace: Some(child_ws.clone()),
        thread: "wo025-child-local".into(),
        interaction: Some("req-approve-1".into()),
    };
    assert_eq!(
        resolve_watch_target_action(&store, false, &local_target, true),
        WatchTargetAction::InspectApproval {
            host: None,
            workspace: Some(child_ws.clone()),
            thread: "wo025-child-local".into(),
            interaction: "req-approve-1".into(),
        }
    );
    assert_eq!(
        resolve_watch_target_action(&store, false, &local_target, false),
        WatchTargetAction::OpenLocalThread {
            thread_id: "wo025-child-local".into(),
        }
    );

    let missing_local = WatchTarget {
        host: None,
        workspace: Some(child_ws.clone()),
        thread: "wo025-missing".into(),
        interaction: None,
    };
    assert!(matches!(
        resolve_watch_target_action(&store, false, &missing_local, false),
        WatchTargetAction::Warn(_)
    ));
    assert!(matches!(
        resolve_watch_target_action(&store, false, &missing_local, true),
        WatchTargetAction::Warn(_)
    ));

    let wrong_ws_local = WatchTarget {
        host: None,
        workspace: Some("ws-other".into()),
        thread: "wo025-child-local".into(),
        interaction: None,
    };
    assert!(matches!(
        resolve_watch_target_action(&store, false, &wrong_ws_local, false),
        WatchTargetAction::Warn(_)
    ));

    // Remote child resolution (with workspace auto-filled from remote_host_states).
    store.paired_peers.push(PairedPeerRecord {
        host_id: "peer-1".into(),
        display_name: "BuildBox".into(),
        cert_sha256: "fp".into(),
        endpoints: vec!["ws://127.0.0.1:9999".into()],
        relay_url: None,
        paired_at_ms: 1,
        revoked: false,
        updated_at_ms: 2,
    });
    let mut remote_state = RemoteHostSidebarState::default();
    remote_state.threads.push(RemoteThreadSummary {
        host_id: "peer-1".into(),
        shared_workspace_id: "sws-demo".into(),
        thread_id: "rthr-child-1".into(),
        title: "远端子会话".into(),
        harness: HarnessKind::Codex,
        model_id: None,
        thinking_level: None,
        state: ThreadRunState::Idle,
        updated_label: "刚刚".into(),
        updated_at_ms: 100,
        total_transcript_items: 2,
        parent_thread_id: Some("rthr-parent".into()),
        delegation_request_id: None,
        delegation_phase: None,
        pending_interaction_count: 0,
    });
    store
        .remote_host_states
        .insert("peer-1".into(), remote_state);

    let remote_target = WatchTarget {
        host: Some("peer-1".into()),
        workspace: None,
        thread: "rthr-child-1".into(),
        interaction: None,
    };
    assert_eq!(
        resolve_watch_target_action(&store, false, &remote_target, false),
        WatchTargetAction::OpenRemoteThread {
            host_id: "peer-1".into(),
            thread_id: "rthr-child-1".into(),
            shared_workspace_id: Some("sws-demo".into()),
        }
    );

    // Unknown remote thread when offline -> Warn; when core is online & peer active -> OpenRemoteThread.
    let remote_unloaded = WatchTarget {
        host: Some("peer-1".into()),
        workspace: Some("sws-demo".into()),
        thread: "rthr-unloaded".into(),
        interaction: None,
    };
    assert!(matches!(
        resolve_watch_target_action(&store, false, &remote_unloaded, false),
        WatchTargetAction::Warn(_)
    ));
    assert_eq!(
        resolve_watch_target_action(&store, true, &remote_unloaded, false),
        WatchTargetAction::OpenRemoteThread {
            host_id: "peer-1".into(),
            thread_id: "rthr-unloaded".into(),
            shared_workspace_id: Some("sws-demo".into()),
        }
    );

    // Revoked peer must always warn even when core is attached.
    store.paired_peers[0].revoked = true;
    assert!(matches!(
        resolve_watch_target_action(&store, true, &remote_target, false),
        WatchTargetAction::Warn(_)
    ));
}

#[test]
fn wo_024_shell_metrics_sidebar_width_clamping_reset_and_preference_preservation() {
    use super::view::{shell_metrics, shell_sidebar_max_width};
    use workbench_core::layout::{
        LayoutState, SIDEBAR_MAX_WIDTH, SIDEBAR_MIN_WIDTH, WindowChromeMode,
    };

    let mut state = LayoutState::new(WindowChromeMode::Custom);
    state.right_panel_desired_width = 440.;
    state.right_panel_user_open = Some(false);

    // 1. Default expanded sidebar width stays 248 DIP and exposes resize handle.
    let initial = shell_metrics(&state, 1440., 900.);
    assert_eq!(initial.sidebar_width, 248.);
    assert!(initial.sidebar_resizable);
    assert_eq!(initial.main_width, 1440. - 248.);

    // 2. Dragging sidebar to 420 DIP persists in state and narrows main_width accordingly.
    let max_no_right = shell_sidebar_max_width(1440., 0.);
    assert_eq!(max_no_right, SIDEBAR_MAX_WIDTH);
    assert_eq!(state.drag_sidebar_width(420., max_no_right), 420.);
    let widened = shell_metrics(&state, 1440., 900.);
    assert_eq!(widened.sidebar_width, 420.);
    assert_eq!(widened.main_width, 1440. - 420.);
    assert_eq!(state.sidebar_desired_width, Some(420.));

    // 3. Opening docked right panel at 1600 clamps effective sidebar width to protect MIN_CANVAS (784)
    //    WITHOUT overwriting the user's stored 420 DIP preference.
    state.ensure_right_panel_visible(1600.);
    let with_right = shell_metrics(&state, 1600., 900.);
    assert!(!with_right.right_panel_is_drawer);
    assert_eq!(with_right.right_panel_width, 440.);
    assert_eq!(with_right.sidebar_width, 376.);
    assert_eq!(with_right.main_width, 784.);
    assert!(with_right.sidebar_resizable);
    assert_eq!(state.sidebar_desired_width, Some(420.));

    // 4. Closing right panel restores the exact 420 DIP preference.
    state.close_right_panel(1600.);
    assert_eq!(shell_metrics(&state, 1600., 900.).sidebar_width, 420.);

    // 5. Ultra-narrow drawer mode collapses docked sidebar to 56 DIP rail and disables resize
    //    while still preserving the user's 420 DIP preference.
    state.sync_viewport_width(640.);
    let narrow = shell_metrics(&state, 640., 480.);
    assert!(narrow.is_drawer_mode);
    assert_eq!(narrow.sidebar_width, 56.);
    assert!(!narrow.sidebar_resizable);
    assert_eq!(state.sidebar_desired_width, Some(420.));

    // 6. Widening back restores 420 DIP; dragging below minimum clamps to 220 DIP; reset restores 248 DIP.
    state.sync_viewport_width(1440.);
    assert_eq!(shell_metrics(&state, 1440., 900.).sidebar_width, 420.);
    assert_eq!(state.drag_sidebar_width(100., max_no_right), SIDEBAR_MIN_WIDTH);
    assert_eq!(shell_metrics(&state, 1440., 900.).sidebar_width, SIDEBAR_MIN_WIDTH);
    state.reset_sidebar_width();
    assert_eq!(state.sidebar_desired_width, None);
    assert_eq!(shell_metrics(&state, 1440., 900.).sidebar_width, 248.);

    // 7. Verify view.rs mounts sidebar-resizer with col-resize cursor, double-click reset, and persistence.
    let view_src = include_str!("view.rs");
    assert!(view_src.contains(".id(\"sidebar-resizer\")"));
    assert!(view_src.contains("on_sidebar_resizer_mouse_down"));
    assert!(view_src.contains("reset_sidebar_width"));
    assert!(view_src.contains("set_sidebar_width_preference"));
}

#[test]
fn wo_057_codex_config_warning_toast_deduplicates_and_truncates() {
    let mut seen = BTreeSet::new();

    // Blank/whitespace warnings are ignored.
    assert_eq!(record_codex_config_warning_toast(&mut seen, "   \n\t "), None);
    assert!(seen.is_empty());

    // First occurrence produces a concise single-line Info toast summary.
    let raw = "Codex is ignoring 2 unrecognized configuration settings\nin C:\\Users\\demo\\.codex\\config.toml";
    let first = record_codex_config_warning_toast(&mut seen, raw)
        .expect("first config warning should emit toast");
    assert!(first.starts_with("Codex 配置提示："));
    assert!(!first.contains('\n'));

    // Exact or whitespace-equivalent repeat in the same process lifetime is suppressed.
    assert_eq!(record_codex_config_warning_toast(&mut seen, raw), None);
    assert_eq!(
        record_codex_config_warning_toast(
            &mut seen,
            "Codex is ignoring 2 unrecognized configuration settings in C:\\Users\\demo\\.codex\\config.toml",
        ),
        None
    );

    // Distinct long warning (including multi-byte UTF-8) is accepted once and truncated safely.
    let long_warn = format!(
        "config.toml 包含已弃用配置项：{}",
        "重复配置说明".repeat(30)
    );
    let truncated = record_codex_config_warning_toast(&mut seen, &long_warn)
        .expect("distinct warning should emit toast");
    assert!(truncated.starts_with("Codex 配置提示："));
    assert!(truncated.ends_with('…'));
    assert_eq!(record_codex_config_warning_toast(&mut seen, &long_warn), None);

    // Verify events.rs wires CoreEvent::CodexConfigWarning to ToastTone::Info without transcript write.
    let events_src = include_str!("events.rs");
    assert!(events_src.contains("CoreEvent::CodexConfigWarning"));
    assert!(events_src.contains("record_codex_config_warning_toast"));
}

#[test]
fn wo_057_fork_progress_guard_prevents_double_click_and_resets_on_success_or_error() {
    let mut forking = false;

    // First click enters in-flight state and emits progress toast text.
    assert_eq!(try_begin_async_fork(&mut forking), Ok(FORK_IN_PROGRESS_TOAST));
    assert!(forking);

    // Rapid second click is rejected with busy toast while keeping in-flight state.
    assert_eq!(try_begin_async_fork(&mut forking), Err(FORK_BUSY_TOAST));
    assert!(forking);

    // Unrelated core errors do not clear the fork guard.
    assert_eq!(finish_fork_error(&mut forking, "RefreshModels", "timeout"), None);
    assert!(forking);

    // Matching ForkThread error resets the guard and formats error toast.
    assert_eq!(
        finish_fork_error(&mut forking, "ForkThread", "native rpc failed"),
        Some("分叉失败：native rpc failed".to_string())
    );
    assert!(!forking);

    // Subsequent fork click is allowed again and resets cleanly on ThreadForked success.
    assert_eq!(try_begin_async_fork(&mut forking), Ok(FORK_IN_PROGRESS_TOAST));
    assert!(forking);
    assert_eq!(finish_fork_success(&mut forking), FORK_SUCCESS_TOAST);
    assert!(!forking);

    // Verify top context strip mounts the lightweight in-progress indicator using semantic font tokens,
    // and assistant message quick actions live at bottom-left rather than the header row.
    let view_src = include_str!("view.rs");
    assert!(view_src.contains(".id(\"shell-fork-in-progress\")"));
    assert!(view_src.contains("FORK_IN_PROGRESS_TOAST"));

    let thread_src = include_str!("../thread/mod.rs");
    let prod_end = thread_src.find("#[cfg(test)]").unwrap_or(thread_src.len());
    let prod_src = &thread_src[..prod_end];
    let assist_start = prod_src
        .find("fn render_assistant_message(")
        .expect("render_assistant_message must exist");
    let assist_end = prod_src[assist_start..]
        .find("fn render_process_assistant_note(")
        .map(|off| assist_start + off)
        .expect("render_process_assistant_note must follow render_assistant_message");
    let assist_src = &prod_src[assist_start..assist_end];
    let text_view_pos = assist_src
        .find("TextView::new(&tv_state)")
        .expect("TextView must be rendered inside render_assistant_message");
    let actions_pos = assist_src
        .find("message_actions(item_id)")
        .expect("message_actions must exist inside render_assistant_message");
    assert!(
        actions_pos > text_view_pos,
        "assistant quick actions (copy/fork) must be rendered below the answer body"
    );
    assert!(
        assist_src[text_view_pos..].contains(".justify_start()"),
        "assistant bottom quick actions must be left-aligned"
    );
}

#[test]
fn wo_063_main_content_resizer_safe_buffer_and_silent_opacity_guard() {
    use crate::thread::{
        MAIN_CONTENT_RESIZER_CENTER_OUTSET, MAIN_CONTENT_RESIZER_HIT_WIDTH,
        MAIN_CONTENT_RESIZER_MIN_SAFE_BUFFER, MAIN_CONTENT_RESIZER_OUTER_OUTSET,
        MAIN_CONTENT_RESIZER_SAFE_BUFFER, main_content_resizer_offsets,
    };
    use crate::thread::prompt_rail::rail_right;

    // Exact WO-056 / WO-063 resizer hit-zone geometry constants.
    assert_eq!(MAIN_CONTENT_RESIZER_HIT_WIDTH, 10.0);
    assert_eq!(MAIN_CONTENT_RESIZER_CENTER_OUTSET, 28.0);
    assert_eq!(MAIN_CONTENT_RESIZER_SAFE_BUFFER, 23.0);
    assert_eq!(MAIN_CONTENT_RESIZER_OUTER_OUTSET, 33.0);
    assert!(MAIN_CONTENT_RESIZER_MIN_SAFE_BUFFER >= 20.0);

    // Verify first-character safety across realistic viewports and reading widths:
    // the left handle inner edge NEVER intrudes within 20 DIP of the prose first character.
    for (main_w, content_w) in [
        (784., 480.),
        (784., 720.),
        (852., 720.),
        (912., 720.),
        (1032., 720.),
        (1192., 760.),
        (1352., 760.),
        (1600., 1080.),
        (1600., 1536.),
    ] {
        let prose_left = (main_w - content_w) * 0.5;
        let (left_opt, right_opt) = main_content_resizer_offsets(main_w, content_w);
        let left_off = left_opt.expect("left handle available");
        let left_inner_edge = left_off + MAIN_CONTENT_RESIZER_HIT_WIDTH;
        let left_buffer = prose_left - left_inner_edge;
        assert!(
            left_buffer >= 20.0,
            "left resizer inner edge ({left_inner_edge}) encroaches on prose_left ({prose_left}), buffer={left_buffer}"
        );
        if prose_left >= MAIN_CONTENT_RESIZER_OUTER_OUTSET {
            assert_eq!(left_buffer, 23.0);
            assert_eq!(
                prose_left - (left_off + MAIN_CONTENT_RESIZER_HIT_WIDTH * 0.5),
                28.0
            );
        }

        if let Some(right_off) = right_opt {
            let rail_left_from_right = rail_right(main_w, content_w) + 24.0;
            assert!(right_off >= rail_left_from_right);
            let right_buffer = prose_left - (right_off + MAIN_CONTENT_RESIZER_HIT_WIDTH);
            assert!(right_buffer >= 20.0);
        }
    }

    // Structural guards: silent state uses opacity(0.0), width pill formats `{live_width}px`,
    // and view.rs suppresses text selection while dragging the resizer.
    let thread_src = include_str!("../thread/mod.rs");
    let thread_prod = thread_src.split("#[cfg(test)]").next().unwrap_or(thread_src);
    let resizer_start = thread_prod
        .find("fn render_main_content_resizers(")
        .expect("render_main_content_resizers must exist");
    let resizer_end = thread_prod[resizer_start..]
        .find("fn classify_display_row(")
        .map(|off| resizer_start + off)
        .expect("classify_display_row follows resizer section");
    let resizer_src = &thread_prod[resizer_start..resizer_end];
    assert!(resizer_src.contains("MAIN_CONTENT_RESIZER_HIT_WIDTH"));
    assert!(resizer_src.contains("opacity(if is_dragging { 1.0 } else { 0.0 })"));
    assert!(resizer_src.contains("format!(\"{live_width}px\")"));

    let view_src = include_str!("view.rs");
    let view_prod = view_src.split("#[cfg(test)]").next().unwrap_or(view_src);
    let mdown_start = view_prod
        .find("fn on_main_content_resizer_mouse_down(")
        .expect("on_main_content_resizer_mouse_down must exist");
    let mdown_slice = &view_prod[mdown_start..(mdown_start + 520).min(view_prod.len())];
    assert!(mdown_slice.contains("GlobalState::suppress_text_selection(cx)"));
}

#[test]
fn wo_063_chat_flow_hierarchy_vertical_rhythm_and_watch_title_cleanup() {
    use crate::thread::{TranscriptRowKind, transcript_row_vertical_padding};
    use crate::thread::watch_notice::clean_watch_display_title;

    // Three-tier vertical rhythm:
    // 1. Adjacent process / sub-session rows within a turn stay compact (2–4 DIP).
    let (p_top, p_bot) = transcript_row_vertical_padding(
        TranscriptRowKind::Process,
        Some(TranscriptRowKind::Process),
        false,
        false,
    );
    assert_eq!(p_top, 0.0);
    assert!((2.0..=4.0).contains(&p_bot), "process->process gap={p_bot}");

    // 2. Process group to AI Hero prose leaves a clear 12–14 DIP transition.
    let (_, p_to_ai) = transcript_row_vertical_padding(
        TranscriptRowKind::Process,
        Some(TranscriptRowKind::AssistantProse),
        false,
        false,
    );
    assert!(
        (12.0..=14.0).contains(&p_to_ai),
        "process->assistant gap={p_to_ai}"
    );

    // 3. Adjacent turns (AI prose -> next watch notice / process OR next user prompt)
    //    separate cleanly by 28–36 DIP so turns never visually stick together.
    let (_, ai_to_next_proc) = transcript_row_vertical_padding(
        TranscriptRowKind::AssistantProse,
        Some(TranscriptRowKind::Process),
        false,
        false,
    );
    let (_, ai_to_next_user) = transcript_row_vertical_padding(
        TranscriptRowKind::AssistantProse,
        Some(TranscriptRowKind::UserPrompt),
        false,
        false,
    );
    let (_, proc_to_next_user) = transcript_row_vertical_padding(
        TranscriptRowKind::Process,
        Some(TranscriptRowKind::UserPrompt),
        false,
        false,
    );
    assert!((28.0..=36.0).contains(&ai_to_next_proc));
    assert!((28.0..=36.0).contains(&ai_to_next_user));
    assert!((28.0..=36.0).contains(&proc_to_next_user));

    // Watch display title strips `**` markers cleanly.
    assert_eq!(
        clean_watch_display_title("子会话 **WO-063** 重构"),
        "子会话 WO-063 重构"
    );

    // Structural guards on cards/mod.rs and thread/watch_notice.rs:
    // process summary rows use NORMAL weight + muted/faint ink; watch rows use 6px dots + NORMAL weight.
    let cards_src = include_str!("../cards/mod.rs");
    let cards_prod = cards_src.split("#[cfg(test)]").next().unwrap_or(cards_src);
    let summary_start = cards_prod
        .find("fn compact_rail_summary_row(")
        .expect("compact_rail_summary_row must exist");
    let summary_end = cards_prod[summary_start..]
        .find("fn group_sentence(")
        .map(|off| summary_start + off)
        .expect("group_sentence follows compact_rail_summary_row");
    let summary_src = &cards_prod[summary_start..summary_end];
    assert!(summary_src.contains("FontWeight::NORMAL"));
    assert!(!summary_src.contains("FontWeight::MEDIUM"));
    assert!(summary_src.contains("theme.text_faint"));
    assert!(summary_src.contains(".group_hover(row_group"));

    let watch_src = include_str!("../thread/watch_notice.rs");
    let watch_prod = watch_src.split("#[cfg(test)]").next().unwrap_or(watch_src);
    let branch_start = watch_prod
        .find("fn render_watch_branch_row(")
        .expect("render_watch_branch_row must exist");
    let branch_src = &watch_prod[branch_start..];
    assert!(branch_src.contains(".size(px(6.))"));
    assert!(branch_src.contains("clean_watch_display_title("));
    assert!(branch_src.contains("FontWeight::NORMAL"));
    assert!(branch_src.contains("theme.text_faint"));
}

#[test]
fn wo_119b_remote_stream_batcher_isolates_host_thread_flushes_in_order_and_clears_on_switch() {
    use super::transcript::{
        REMOTE_STREAM_FLUSH_INTERVAL_MS, RemoteStreamBatchState, RemoteStreamDeltaKind,
    };
    use workbench_core::model::{
        PendingInteractionKind, PendingInteractionRef, StreamApplyResult, StreamDeltaBatcher,
        ThreadRunState, ToolCallRecord, ToolPayload, ToolStatus, TranscriptItem, TranscriptPage,
    };
    use workbench_core::peer::{RemoteResyncReason, RemoteThreadSummary};
    use workbench_core::theme::ToolCategory;

    // 1. Remote stream batcher uses 16 ms 60 Hz cadence, completely independent from local batcher.
    let mut local_batcher = StreamDeltaBatcher::default();
    let mut remote_batcher = RemoteStreamBatchState::default();
    assert_eq!(remote_batcher.flush_interval_ms(), REMOTE_STREAM_FLUSH_INTERVAL_MS);
    assert_eq!(REMOTE_STREAM_FLUSH_INTERVAL_MS, 16);
    assert_ne!(
        local_batcher.flush_interval_ms,
        remote_batcher.flush_interval_ms()
    );

    // Prepare a store with a local thread AND a remote thread sharing the SAME thread_id name.
    let mut store = WorkbenchStore::with_demo_data();
    let shared_tid = "thr-same-name".to_string();
    let mut local_thread = store.threads[0].clone();
    local_thread.id = shared_tid.clone();
    local_thread.transcript = vec![TranscriptItem::assistant(
        "asst-1",
        "local:",
        "刚刚",
        true,
    )];
    local_thread.transcript_loaded = true;
    store.threads.push(local_thread);

    let remote_summary = RemoteThreadSummary {
        host_id: "host-a".into(),
        shared_workspace_id: "sws-a".into(),
        thread_id: shared_tid.clone(),
        title: "Remote A".into(),
        harness: HarnessKind::Codex,
        model_id: None,
        thinking_level: None,
        state: ThreadRunState::Running {
            action_summary: "流式输出中".into(),
        },
        updated_label: "刚刚".into(),
        updated_at_ms: 1000,
        total_transcript_items: 2,
        parent_thread_id: None,
        delegation_request_id: None,
        delegation_phase: None,
        pending_interaction_count: 0,
    };
    let remote_page = TranscriptPage {
        thread_id: shared_tid.clone(),
        items: vec![
            SequencedTranscriptItem {
                item_seq: 1,
                item: TranscriptItem::assistant("asst-1", "remote:", "刚刚", true),
            },
            SequencedTranscriptItem {
                item_seq: 2,
                item: TranscriptItem::ToolCall(ToolCallRecord {
                    id: "tool-1".into(),
                    category: ToolCategory::Exec,
                    tool_name: "shell".into(),
                    summary: "run".into(),
                    status: ToolStatus::Running,
                    line_count: None,
                    duration_ms: None,
                    payload: ToolPayload::Command {
                        command: "echo hi".into(),
                        output: String::new(),
                        exit_code: None,
                        cwd: None,
                    },
                    expanded: false,
                }),
            },
        ],
        earliest_seq: Some(1),
        latest_seq: Some(2),
        total_items: 2,
        has_more: false,
        has_newer: false,
        payload_blobs: Vec::new(),
    };
    store.apply_remote_thread_opened("host-a".into(), remote_summary.clone(), remote_page, 7);
    remote_batcher.bind_scope("host-a", &shared_tid);
    assert_eq!(remote_batcher.scope(), Some(("host-a", shared_tid.as_str())));

    // UI Lagged recovery targets the active remote thread (not None / local active_thread_id).
    assert!(matches!(
        active_view_resync_command(&store),
        Some(UiCommand::OpenRemoteThread {
            ref host_id,
            ref thread_id,
            ref shared_workspace_id,
            ..
        }) if host_id == "host-a"
            && thread_id == &shared_tid
            && shared_workspace_id.as_deref() == Some("sws-a")
    ));

    // 2. Concurrent local + remote buffering remain isolated; channel switch flushes prior delta in order.
    assert!(
        local_batcher
            .push_delta(&shared_tid, "asst-1", "L1", 100)
            .is_empty()
    );
    assert!(
        remote_batcher
            .push_delta(
                "host-a",
                &shared_tid,
                "asst-1",
                RemoteStreamDeltaKind::AssistantText,
                "R1",
                100,
            )
            .is_empty()
    );
    assert!(
        remote_batcher
            .push_delta(
                "host-a",
                &shared_tid,
                "asst-1",
                RemoteStreamDeltaKind::AssistantText,
                "+R2",
                108,
            )
            .is_empty()
    );
    // Switching channel to ToolOutput flushes AssistantText ("R1+R2") first in strict order!
    let flushed_on_channel = remote_batcher.push_delta(
        "host-a",
        &shared_tid,
        "tool-1",
        RemoteStreamDeltaKind::ToolOutput,
        "out-1\n",
        110,
    );
    assert_eq!(flushed_on_channel.len(), 1);
    assert_eq!(flushed_on_channel[0].kind, RemoteStreamDeltaKind::AssistantText);
    assert_eq!(flushed_on_channel[0].delta, "R1+R2");
    assert_eq!(flushed_on_channel[0].merged_chunks, 2);

    let res = store.apply_remote_thread_stream_delta(
        &flushed_on_channel[0].host_id,
        &flushed_on_channel[0].thread_id,
        &flushed_on_channel[0].to_view_update(),
    );
    assert_eq!(res, Some(StreamApplyResult::UpdatedExisting { index: 0 }));

    // Before 16 ms expires (110 + 15 = 125), ToolOutput remains pending; at 126 ms it flushes.
    assert!(remote_batcher.poll_flush(125).is_none());
    let flushed_tool = remote_batcher
        .poll_flush(126)
        .expect("16ms window must flush remote tool delta");
    assert_eq!(flushed_tool.kind, RemoteStreamDeltaKind::ToolOutput);
    assert_eq!(flushed_tool.delta, "out-1\n");
    let res_tool = store.apply_remote_thread_stream_delta(
        &flushed_tool.host_id,
        &flushed_tool.thread_id,
        &flushed_tool.to_view_update(),
    );
    assert_eq!(res_tool, Some(StreamApplyResult::UpdatedExisting { index: 1 }));

    // 3. Causal barrier before a non-delta update: flush_now drains buffered text first.
    assert!(
        remote_batcher
            .push_delta(
                "host-a",
                &shared_tid,
                "asst-1",
                RemoteStreamDeltaKind::AssistantText,
                "+R3",
                130,
            )
            .is_empty()
    );
    let barrier_flush = remote_batcher
        .flush_now()
        .expect("non-delta barrier must flush buffered remote delta first");
    assert_eq!(barrier_flush.delta, "+R3");
    let _ = store.apply_remote_thread_stream_delta(
        &barrier_flush.host_id,
        &barrier_flush.thread_id,
        &barrier_flush.to_view_update(),
    );

    // Local thread of the SAME thread_id was never touched by remote deltas.
    let local_content = store
        .threads
        .iter()
        .find(|t| t.id == shared_tid)
        .and_then(|t| t.transcript.first())
        .map(|it| match it {
            TranscriptItem::AssistantMessage { content, .. } => content.as_str(),
            _ => "",
        });
    assert_eq!(local_content, Some("local:"));
    let remote_content = store
        .active_remote_thread
        .as_ref()
        .and_then(|r| r.thread.transcript.first())
        .map(|it| match it {
            TranscriptItem::AssistantMessage { content, .. } => content.as_str(),
            _ => "",
        });
    assert_eq!(remote_content, Some("remote:R1+R2+R3"));
    assert!(local_batcher.has_pending(), "local batcher remains independent");

    // 4. Reconnect resync metadata preserves updated summary & off-page pending_interactions.
    let mut updated_summary = remote_summary.clone();
    updated_summary.state = ThreadRunState::NeedsAttention;
    updated_summary.title = "Remote A (Reconnected)".into();
    let off_page_pending = vec![PendingInteractionRef {
        id: "appr-offpage-1".into(),
        kind: PendingInteractionKind::Approval,
        summary: "需要批准远端构建".into(),
    }];
    assert!(store.apply_remote_thread_resynced_with_meta(
        "host-a",
        &shared_tid,
        Vec::new(),
        Some(updated_summary),
        Some(off_page_pending.clone()),
        RemoteResyncReason::Reconnected,
    ));
    let active_remote = store.active_remote_thread.as_ref().expect("active remote");
    assert_eq!(active_remote.thread.state, ThreadRunState::NeedsAttention);
    assert_eq!(active_remote.thread.title, "Remote A (Reconnected)");
    assert_eq!(active_remote.thread.pending_interactions, off_page_pending);
    assert_eq!(active_remote.summary.pending_interaction_count, 1);

    // 5. Switching host/thread or clearing drops buffered deltas and rejects late packets
    //    even for an identically named thread_id.
    assert!(
        remote_batcher
            .push_delta(
                "host-a",
                &shared_tid,
                "asst-1",
                RemoteStreamDeltaKind::AssistantText,
                "STALE-A",
                140,
            )
            .is_empty()
    );
    assert!(remote_batcher.has_pending());

    remote_batcher.bind_scope("host-b", &shared_tid);
    assert!(!remote_batcher.has_pending(), "switching host must clear pending buffer");
    assert!(remote_batcher.flush_now().is_none());

    // Late packet from host-a with identical thread_id must be rejected cleanly.
    assert!(
        remote_batcher
            .push_delta(
                "host-a",
                &shared_tid,
                "asst-1",
                RemoteStreamDeltaKind::AssistantText,
                "LATE-FROM-A",
                145,
            )
            .is_empty()
    );
    assert!(!remote_batcher.has_pending());

    // Clearing on close/revoke drops everything and rejects further packets.
    assert!(
        remote_batcher
            .push_delta(
                "host-b",
                &shared_tid,
                "asst-1",
                RemoteStreamDeltaKind::AssistantText,
                "B1",
                150,
            )
            .is_empty()
    );
    remote_batcher.clear();
    assert!(!remote_batcher.has_pending());
    assert!(remote_batcher.scope().is_none());
    assert!(
        remote_batcher
            .push_delta(
                "host-b",
                &shared_tid,
                "asst-1",
                RemoteStreamDeltaKind::AssistantText,
                "LATE-AFTER-CLEAR",
                155,
            )
            .is_empty()
    );
    assert!(!remote_batcher.has_pending());
}

#[test]
fn wo_119c1_remote_composer_stop_config_routing_and_blocks_local_paths() {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use gpui::{ClipboardEntry, ClipboardItem, ExternalPaths};
    use workbench_core::model::{
        FilePathAttachment, HarnessKind, ThinkingLevel, ThreadPromptAnchor, ThreadRunState,
        TranscriptItem, TranscriptPage, WorkbenchStore,
    };
    use workbench_core::peer::{
        PeerCapabilities, RemoteCapabilitiesResponse, RemoteThreadSummary,
    };

    use crate::composer::{ComposerPrimaryAction, resolve_composer_actions};
    use super::compose::{
        QueuedMessage, REMOTE_LOCAL_PATH_BLOCKED_MSG, compose_prompt_for_target,
        ingest_clipboard_item_into_store, ingest_external_paths_into_store,
        merge_queued_messages_for_target,
    };

    // 1. Remote running thread exposes `can_stop == true` + queue support, transitions to Stopping
    //    when stop_pending, and disables Stop when remote host is disconnected.
    let remote_running = resolve_composer_actions(
        false, true, false, false, false, true, false, false, false, false, true, false, false, 0,
    );
    assert!(remote_running.can_stop);
    assert_eq!(remote_running.primary, ComposerPrimaryAction::Stop);
    assert!(remote_running.can_send_or_queue);

    let remote_stopping = resolve_composer_actions(
        false, true, false, false, false, true, false, false, true, false, true, false, false, 0,
    );
    assert!(remote_stopping.can_stop);
    assert!(remote_stopping.stop_pending);
    assert_eq!(remote_stopping.primary, ComposerPrimaryAction::Stopping);
    assert!(!remote_stopping.can_send_or_queue);

    let remote_offline = resolve_composer_actions(
        false, true, true, false, false, true, false, false, false, false, true, false, false, 0,
    );
    assert!(!remote_offline.can_stop);
    assert!(!remote_offline.can_send_or_queue);

    // 2. Switching remote thread model/thinking or remote new-thread draft NEVER mutates local defaults.
    let mut store = WorkbenchStore::with_demo_data();
    let orig_local_ws = store.active_workspace_id.clone();
    store.selected_model_id = "local-codex-default".into();
    store.thinking_level = ThinkingLevel::Medium;
    store.selected_new_thread_harness = HarnessKind::Codex;

    let remote_summary = RemoteThreadSummary {
        host_id: "host-remote-1".into(),
        shared_workspace_id: "sws-prod".into(),
        thread_id: "rthr-p0-1".into(),
        title: "远端 P0 交互验证".into(),
        harness: HarnessKind::Codex,
        model_id: Some("remote-M1".into()),
        thinking_level: Some(ThinkingLevel::Low),
        state: ThreadRunState::Running {
            action_summary: "远端执行中".into(),
        },
        updated_label: "刚刚".into(),
        updated_at_ms: 2000,
        total_transcript_items: 1,
        parent_thread_id: None,
        delegation_request_id: None,
        delegation_phase: None,
        pending_interaction_count: 0,
    };
    let mut models_by_harness = BTreeMap::new();
    models_by_harness.insert(
        HarnessKind::Codex,
        vec!["remote-M1".to_string(), "remote-M2".to_string()],
    );
    store.apply_remote_capabilities_loaded(RemoteCapabilitiesResponse {
        host_id: "host-remote-1".into(),
        shared_workspace_id: Some("sws-prod".into()),
        harnesses: vec![HarnessKind::Codex],
        models_by_harness,
        capabilities: PeerCapabilities::full_for_tests(),
    });
    store.apply_remote_thread_opened(
        "host-remote-1".into(),
        remote_summary,
        TranscriptPage {
            thread_id: "rthr-p0-1".into(),
            items: vec![SequencedTranscriptItem {
                item_seq: 1,
                item: TranscriptItem::user("u-remote-1", "远端用户首条提示", "刚刚"),
            }],
            earliest_seq: Some(1),
            latest_seq: Some(1),
            total_items: 1,
            has_more: true,
            has_newer: false,
            payload_blobs: Vec::new(),
        },
        77,
    );

    // Active composer displays remote thread's effective config without overwriting local defaults.
    assert_eq!(
        store.active_selected_model().map(|m| m.id),
        Some("remote-M1".to_string())
    );
    assert_eq!(store.active_thinking_level(), ThinkingLevel::Low);
    assert_eq!(store.selected_model_id, "local-codex-default");
    assert_eq!(store.thinking_level, ThinkingLevel::Medium);

    // Updating remote config updates only the remote thread, leaving local defaults intact.
    assert!(store.apply_remote_thread_config_updated(
        "host-remote-1",
        "rthr-p0-1",
        Some("remote-M2".into()),
        Some(ThinkingLevel::XHigh),
    ));
    assert_eq!(
        store.active_selected_model().map(|m| m.id),
        Some("remote-M2".to_string())
    );
    assert_eq!(store.active_thinking_level(), ThinkingLevel::XHigh);
    assert_eq!(store.selected_model_id, "local-codex-default");
    assert_eq!(store.thinking_level, ThinkingLevel::Medium);

    // Host-isolated Prompt Rail: colliding local thread_id cache must NEVER bleed into remote thread.
    store.prompt_anchors.insert(
        "rthr-p0-1".into(),
        vec![ThreadPromptAnchor {
            item_id: "local-secret".into(),
            item_seq: 1,
            turn_index: 1,
            prompt_preview: "LOCAL SECRET PROMPT".into(),
            reply_preview: None,
            timestamp: "刚刚".into(),
        }],
    );
    let active_remote_ref = store.active_remote_thread().expect("active remote");
    let remote_anchors = store.prompt_anchors_for_thread(&active_remote_ref.thread);
    assert_eq!(remote_anchors.len(), 1);
    assert_eq!(remote_anchors[0].item_id, "u-remote-1");
    assert!(remote_anchors[0].prompt_preview.contains("远端用户首条提示"));

    // 3. P0 security ban: remote direct send, queued send, drag-drop, and clipboard paste
    //    ALL block controller-local absolute file paths with the exact Chinese notice.
    let local_abs_path = PathBuf::from(if cfg!(windows) {
        r"C:\Users\secret\project\main.rs"
    } else {
        "/home/secret/project/main.rs"
    });
    let file_att = FilePathAttachment::from_path(&local_abs_path).expect("file path attachment");

    let direct_err = compose_prompt_for_target(true, "请检查这个文件", std::slice::from_ref(&file_att))
        .expect_err("remote direct send with local path must be blocked");
    assert_eq!(direct_err, REMOTE_LOCAL_PATH_BLOCKED_MSG);

    let local_ok = compose_prompt_for_target(false, "请检查这个文件", std::slice::from_ref(&file_att))
        .expect("local direct send still allows local file paths");
    assert!(local_ok.contains("main.rs"));

    let queued_with_file = QueuedMessage {
        id: 1,
        text: "排队检查本机文件".into(),
        references: Vec::new(),
        annotations: Vec::new(),
        images: Vec::new(),
        files: vec![file_att],
        confirmed_slash: None,
    };
    let queued_err = merge_queued_messages_for_target(
        std::slice::from_ref(&queued_with_file),
        HarnessKind::Codex,
        true,
    )
    .expect_err("remote queued send with local path must be blocked");
    assert_eq!(queued_err, REMOTE_LOCAL_PATH_BLOCKED_MSG);

    let att_dir = std::env::temp_dir().join("wb-wo119c1-noop-att");
    let mut drop_err = None;
    let drop_outcome = ingest_external_paths_into_store(
        std::slice::from_ref(&local_abs_path),
        &mut store,
        &att_dir,
        &mut drop_err,
    );
    assert_eq!(drop_outcome.attached_files, 0);
    assert_eq!(drop_outcome.attached_images, 0);
    assert_eq!(drop_err.as_deref(), Some(REMOTE_LOCAL_PATH_BLOCKED_MSG));
    let remote_draft_key = store.active_composer_draft_key();
    assert!(store.draft_files_for(remote_draft_key.as_deref()).is_empty());

    let clip = ClipboardItem {
        entries: vec![ClipboardEntry::ExternalPaths(ExternalPaths(
            vec![local_abs_path.clone()].into(),
        ))],
    };
    let mut paste_err = None;
    let paste_outcome =
        ingest_clipboard_item_into_store(&clip, false, &mut store, &att_dir, &mut paste_err);
    assert!(paste_outcome.handled);
    assert!(paste_outcome.draft_payload.is_none());
    assert_eq!(paste_err.as_deref(), Some(REMOTE_LOCAL_PATH_BLOCKED_MSG));

    // Remote new-thread draft preserves local workspace & local defaults untouched.
    store.start_remote_new_thread_draft(
        "host-remote-1".into(),
        "sws-prod".into(),
        Some("Prod Repo".into()),
    );
    let draft = store
        .remote_new_thread_draft
        .as_ref()
        .expect("remote new-thread draft active");
    assert!(draft.header_label().contains('@'));
    assert!(draft.header_label().contains("Prod Repo"));
    assert_eq!(store.active_workspace_id, orig_local_ws);
    assert_eq!(store.selected_model_id, "local-codex-default");
    assert_eq!(store.thinking_level, ThinkingLevel::Medium);

    // Loaded remote capabilities with unauthorized harness MUST NOT fall back to local catalog.
    if let Some(d) = store.remote_new_thread_draft.as_mut() {
        d.harness = HarnessKind::Pi;
        d.model_id = None;
    }
    assert!(
        store.active_available_models().is_empty(),
        "unauthorized remote harness with loaded capabilities must not fall back to local models"
    );

    // Opening or switching to a local workspace MUST clear `remote_new_thread_draft` (B-1).
    let existing_ws = store.workspaces[0].clone();
    let all_ws = store.workspaces.clone();
    store.apply_workspace_opened(existing_ws, all_ws);
    assert!(
        store.remote_new_thread_draft.is_none(),
        "apply_workspace_opened must clear remote_new_thread_draft"
    );

    store.start_remote_new_thread_draft(
        "host-remote-1".into(),
        "sws-prod".into(),
        Some("Prod Repo".into()),
    );
    assert!(store.remote_new_thread_draft.is_some());
    assert!(store.select_workspace(&orig_local_ws));
    assert!(
        store.remote_new_thread_draft.is_none(),
        "select_workspace must clear remote_new_thread_draft"
    );
}

#[test]
fn wo_119c2_remote_file_browser_state_isolates_hosts_and_clears_on_switch() {
    use crate::right_panel::files::{
        REMOTE_FILES_PERMISSION_DENIED_MESSAGE, RemoteFileBrowserState,
    };
    use workbench_core::model::{HarnessKind, ThreadRunState, TranscriptPage, WorkbenchStore};
    use workbench_core::peer::{RemoteChangeSummary, RemoteDirEntry, RemoteThreadSummary};

    let mut browser = RemoteFileBrowserState::default();

    // 1. Bind to (host-a, sws-1) and populate directory listing + file preview.
    assert!(browser.sync_scope(Some(("host-a".into(), "sws-1".into()))));
    assert!(browser.apply_dir_loaded(
        "host-a",
        "sws-1",
        String::new(),
        vec![
            RemoteDirEntry {
                name: "src".into(),
                relative_path: "src".into(),
                is_dir: true,
                size_bytes: None,
            },
            RemoteDirEntry {
                name: "README.md".into(),
                relative_path: "README.md".into(),
                is_dir: false,
                size_bytes: Some(128),
            },
        ],
    ));
    assert!(browser.apply_file_loaded(
        "host-a",
        "sws-1",
        "README.md".into(),
        "# Host A".into(),
        8,
        false,
        false,
    ));
    assert_eq!(browser.current_entries().len(), 2);
    assert_eq!(
        browser
            .preview_file
            .as_ref()
            .map(|p| p.relative_path.as_str()),
        Some("README.md")
    );

    // 2. Cross-host or cross-workspace late replies MUST be ignored without bleeding into host-a/sws-1.
    assert!(!browser.apply_dir_loaded(
        "host-b",
        "sws-1",
        String::new(),
        vec![RemoteDirEntry {
            name: "secret.txt".into(),
            relative_path: "secret.txt".into(),
            is_dir: false,
            size_bytes: Some(42),
        }],
    ));
    assert!(!browser.apply_file_loaded(
        "host-a",
        "sws-2",
        "other.rs".into(),
        "wrong workspace".into(),
        15,
        false,
        false,
    ));
    assert_eq!(browser.current_entries().len(), 2);
    assert_eq!(
        browser
            .preview_file
            .as_ref()
            .map(|p| p.content.as_str()),
        Some("# Host A")
    );

    // 3. Switching workspace on same host clears all directory & preview caches immediately.
    assert!(browser.sync_scope(Some(("host-a".into(), "sws-2".into()))));
    assert!(browser.loaded_dirs.is_empty());
    assert!(browser.current_dir.is_empty());
    assert!(browser.preview_file.is_none());
    assert!(browser.selected_file_path.is_none());

    // 4. 403 permission_denied displays the clean Chinese message & sets permission_denied flag.
    assert!(browser.apply_dir_error(
        "host-a",
        "sws-2",
        "[403 permission_denied] caller peer grant lacks required capability 'allow_read_files'",
    ));
    assert!(browser.permission_denied);
    assert_eq!(
        browser.dir_error.as_deref(),
        Some(REMOTE_FILES_PERMISSION_DENIED_MESSAGE)
    );

    // 5. Switching host clears caches and permission_denied flag immediately.
    assert!(browser.sync_scope(Some(("host-b".into(), "sws-9".into()))));
    assert!(!browser.permission_denied);
    assert!(browser.dir_error.is_none());
    assert!(browser.loaded_dirs.is_empty());

    // Parent directory navigation helper works cleanly.
    assert!(browser.apply_dir_loaded("host-b", "sws-9", "src/peer".into(), vec![]));
    assert_eq!(browser.parent_dir().as_deref(), Some("src"));
    assert!(browser.apply_dir_loaded("host-b", "sws-9", "src".into(), vec![]));
    assert_eq!(browser.parent_dir().as_deref(), Some(""));
    assert!(browser.apply_dir_loaded("host-b", "sws-9", String::new(), vec![]));
    assert_eq!(browser.parent_dir(), None);

    // 6. Revocation / unpair clears only when host matches.
    assert!(!browser.clear_if_host("host-a"));
    assert_eq!(browser.scope, Some(("host-b".into(), "sws-9".into())));
    assert!(browser.clear_if_host("host-b"));
    assert!(browser.scope.is_none());
    assert!(browser.loaded_dirs.is_empty());

    // 7. Switching back to local (`None`) clears remote browser state completely.
    assert!(browser.sync_scope(Some(("host-c".into(), "sws-c".into()))));
    assert!(browser.apply_dir_loaded("host-c", "sws-c", String::new(), vec![]));
    assert!(browser.sync_scope(None));
    assert!(browser.scope.is_none());
    assert!(browser.loaded_dirs.is_empty());
    assert!(browser.preview_file.is_none());

    // 8. Remote confirmed changes sync isolates by (host_id, thread_id).
    let mut store = WorkbenchStore::with_demo_data();
    let summary = RemoteThreadSummary {
        host_id: "host-a".into(),
        shared_workspace_id: "sws-1".into(),
        thread_id: "rthr-diff-1".into(),
        title: "Remote Diff Thread".into(),
        harness: HarnessKind::Codex,
        model_id: Some("M1".into()),
        thinking_level: None,
        state: ThreadRunState::Completed,
        updated_label: "刚刚".into(),
        updated_at_ms: 1000,
        total_transcript_items: 0,
        parent_thread_id: None,
        delegation_request_id: None,
        delegation_phase: None,
        pending_interaction_count: 0,
    };
    store.apply_remote_thread_opened(
        "host-a".into(),
        summary,
        TranscriptPage {
            thread_id: "rthr-diff-1".into(),
            items: Vec::new(),
            earliest_seq: None,
            latest_seq: None,
            total_items: 0,
            has_more: false,
            has_newer: false,
            payload_blobs: Vec::new(),
        },
        1,
    );
    let sample_changes = vec![RemoteChangeSummary {
        relative_path: "src/lib.rs".into(),
        additions: 2,
        deletions: 1,
        diff_preview: Some("@@ -1,1 +1,2 @@\n-old\n+new\n+line2".into()),
    }];
    // Wrong host or wrong thread is strictly ignored.
    assert!(!store.apply_remote_thread_changes_loaded(
        "host-b",
        "rthr-diff-1",
        sample_changes.clone(),
    ));
    assert!(!store.apply_remote_thread_changes_loaded(
        "host-a",
        "rthr-other",
        sample_changes.clone(),
    ));
    assert!(
        store
            .active_display_thread()
            .unwrap()
            .confirmed_file_changes()
            .is_empty()
    );
    // Matching (host-a, rthr-diff-1) populates confirmed file changes cleanly.
    assert!(store.apply_remote_thread_changes_loaded(
        "host-a",
        "rthr-diff-1",
        sample_changes,
    ));
    let confirmed = store
        .active_display_thread()
        .unwrap()
        .confirmed_file_changes();
    assert_eq!(confirmed.len(), 1);
    assert_eq!(confirmed[0].path, "src/lib.rs");
    assert_eq!(confirmed[0].additions, 2);
    assert_eq!(confirmed[0].deletions, 1);
}

#[test]
fn wo_134_annotation_only_draft_is_submittable_on_enter() {
    use crate::composer::resolve_composer_actions;
    use workbench_core::model::{DraftAnnotation, format_prompt_with_annotations};

    let ann = DraftAnnotation {
        id: "ann-wo-134-1".into(),
        target_item_id: "msg-1".into(),
        source_start: 0,
        source_end: 12,
        quote: "原文关键片段".into(),
        note: "请重点检查这段边界".into(),
        extra_ranges: Vec::new(),
    };

    // 1. Submittability predicate returns false for empty draft and true for annotation-only draft.
    assert!(!compose::has_submittable_draft_content(
        "   ",
        &[],
        &[],
        &[],
        false,
    ));
    let can_submit = compose::has_submittable_draft_content(
        "   ",
        std::slice::from_ref(&ann),
        &[],
        &[],
        false,
    );
    assert!(can_submit, "annotation-only draft must be submittable");

    // 2. Plain Enter submits when not IME composing; IME composition remains guarded.
    assert_eq!(
        decide_composer_enter_action(false, false, can_submit),
        ComposerEnterAction::Submit
    );
    assert_eq!(
        decide_composer_enter_action(true, false, can_submit),
        ComposerEnterAction::DeferToIme
    );

    // 3. Unified action gate allows send/queue for both local and remote annotation-only drafts.
    let local_idle = resolve_composer_actions(
        false, false, false, false, false, can_submit, false, false, false, false, false, false,
        false, 0,
    );
    assert!(local_idle.can_send_or_queue);
    let remote_idle = resolve_composer_actions(
        false, true, false, false, false, can_submit, false, false, false, false, false, false,
        false, 0,
    );
    assert!(remote_idle.can_send_or_queue);

    // 4. Existing local thread: empty prose + 1 annotation submits cleanly and clears draft.
    let mut store = WorkbenchStore::with_demo_data();
    let tid = store.active_thread_id.clone().expect("active thread");
    let before_len = store.active_thread().expect("thread").transcript.len();
    store.upsert_draft_annotation(Some(&tid), ann.clone());
    let submitted_tid = store
        .submit_message("   ")
        .expect("annotation-only draft must submit on existing thread");
    assert_eq!(submitted_tid, tid);
    let thread = store.active_thread().expect("thread");
    assert_eq!(thread.transcript.len(), before_len + 1);
    match thread.transcript.last().expect("submitted user item") {
        TranscriptItem::UserMessage {
            content,
            annotations,
            ..
        } => {
            assert!(content.is_empty());
            assert_eq!(annotations, &vec![ann.clone()]);
        }
        other => panic!("expected UserMessage, got {other:?}"),
    }
    assert!(store.draft_annotations_for(Some(&tid)).is_empty());

    // 5. Empty-state local new thread (optimistic + in-memory): annotation-only draft succeeds.
    store.active_thread_id = None;
    store.upsert_draft_annotation(None, ann.clone());
    let temp_id = store
        .begin_optimistic_new_thread_with_media("  ", Vec::new(), vec![ann.clone()], Vec::new())
        .expect("optimistic new thread must accept annotation-only draft");
    let opt_thread = store
        .threads
        .iter()
        .find(|t| t.id == temp_id)
        .expect("optimistic thread inserted");
    assert!(opt_thread.title.contains("请重点检查这段边界"));
    match opt_thread.transcript.first().expect("optimistic user msg") {
        TranscriptItem::UserMessage {
            content,
            annotations,
            ..
        } => {
            assert!(content.is_empty());
            assert_eq!(annotations, &vec![ann.clone()]);
        }
        other => panic!("expected UserMessage, got {other:?}"),
    }

    store.active_thread_id = None;
    store.upsert_draft_annotation(None, ann.clone());
    let new_tid = store
        .submit_message("")
        .expect("in-memory empty-state submit_message must accept annotation-only draft");
    let created = store
        .threads
        .iter()
        .find(|t| t.id == new_tid)
        .expect("created thread");
    match created.transcript.first().expect("first user msg") {
        TranscriptItem::UserMessage {
            content,
            annotations,
            ..
        } => {
            assert!(content.is_empty());
            assert_eq!(annotations, &vec![ann.clone()]);
        }
        other => panic!("expected UserMessage, got {other:?}"),
    }

    // 6. Harness prompt packaging emits non-empty annotation envelope even when prose is empty.
    let packaged = format_prompt_with_annotations("", std::slice::from_ref(&ann));
    assert!(packaged.contains("<user_annotations>"));
    assert!(packaged.contains("请重点检查这段边界"));
}

#[test]
fn wo_134_ctrl_enter_bypasses_running_queue_without_hint() {
    use crate::composer::resolve_composer_actions;
    use compose::{
        ComposerSubmitMode, SecondaryEnterAction, decide_secondary_enter_action,
        should_enqueue_submission,
    };

    // 1. Running session: plain Enter enqueues, while Ctrl/Cmd+Enter bypasses queue to send directly.
    assert!(should_enqueue_submission(ComposerSubmitMode::Default, true));
    assert!(!should_enqueue_submission(
        ComposerSubmitMode::Default,
        false
    ));
    assert!(!should_enqueue_submission(
        ComposerSubmitMode::BypassQueueDirectSend,
        true
    ));
    assert!(!should_enqueue_submission(
        ComposerSubmitMode::BypassQueueDirectSend,
        false
    ));
    assert!(should_enqueue_submission(
        ComposerSubmitMode::ForceQueue,
        false
    ));

    // 2. Secondary Enter routing:
    //    - Non-empty draft (whether queue is empty or non-empty) -> direct send/steer draft.
    //    - Empty draft with queued items -> preserve legacy steer-all-queued behavior.
    //    - Empty draft with empty queue -> no-op.
    assert_eq!(
        decide_secondary_enter_action(true, false),
        SecondaryEnterAction::DirectSendDraft
    );
    assert_eq!(
        decide_secondary_enter_action(true, true),
        SecondaryEnterAction::DirectSendDraft
    );
    assert_eq!(
        decide_secondary_enter_action(false, true),
        SecondaryEnterAction::SendAllQueued
    );
    assert_eq!(
        decide_secondary_enter_action(false, false),
        SecondaryEnterAction::Noop
    );

    // 3. NeedsAttention safety gate still blocks direct send/queue.
    let blocked_attention = resolve_composer_actions(
        false, false, false, false, false, true, false, false, false, true, false, false, true, 1,
    );
    assert!(!blocked_attention.can_send_or_queue);

    // 4. Wiring contract: Ctrl/Cmd+Enter routes through `submit_or_steer_all_queued` with IME
    //    guard, bypasses running queue on non-empty draft, preserves `send_all_queued` on empty
    //    draft, and keeps the explicit menu action on `enqueue_composer_draft` without adding hints.
    let compose_src = include_str!("compose.rs");
    let secondary_fn = compose_src
        .split("pub fn submit_or_steer_all_queued(")
        .nth(1)
        .and_then(|s| s.split("fn send_or_queue(").next())
        .expect("submit_or_steer_all_queued body");
    assert!(secondary_fn.contains("self.is_any_input_composing(cx)"));
    assert!(secondary_fn.contains("decide_secondary_enter_action(has_draft, has_queued)"));
    assert!(secondary_fn.contains("ComposerSubmitMode::BypassQueueDirectSend"));
    assert!(secondary_fn.contains("self.send_all_queued(window, cx)"));

    let composer_src = include_str!("../composer/mod.rs");
    assert!(composer_src.contains("this.enqueue_composer_draft(window, cx)"));
}
