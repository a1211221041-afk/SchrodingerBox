use super::super::*;
use super::wait_event;

fn grant_peer_test_access(
    host: &CoreHandle,
    guard: &mut EventSeqGuard,
    peer_id: &str,
    shared_ws_ids: &[&str],
) {
    let mut allowed_models = BTreeMap::new();
    allowed_models.insert(
        HarnessKind::Codex,
        vec![
            "gpt-6".into(),
            "gpt-5.4".into(),
            "gpt-5.3-codex".into(),
            "gpt-5.2-codex".into(),
        ],
    );
    allowed_models.insert(HarnessKind::Pi, vec!["gpt-5.4".into()]);
    allowed_models.insert(HarnessKind::Agy, vec!["gpt-5.4".into()]);
    host.try_send(UiCommand::UpdatePeerGrant {
        peer_id: peer_id.to_string(),
        expected_version: 0,
        draft: crate::peer::PeerGrantDraft {
            allowed_workspace_ids: shared_ws_ids.iter().map(|s| (*s).to_string()).collect(),
            allowed_harnesses: vec![HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy],
            allowed_models,
            capabilities: crate::peer::PeerCapabilities::full_for_tests(),
            expires_at_ms: None,
        },
    })
    .unwrap();
    loop {
        if let CoreEvent::PeerGrantUpdated { grant } = wait_event(host, guard).event
            && grant.peer_id == peer_id
        {
            break;
        }
    }
}

#[test]
fn m6_06_remove_paired_peer_revokes_mtls_trust_and_closes_active_remote_view() {
    let now = unix_epoch_ms();
    let dir_a = std::env::temp_dir().join(format!(
        "gpui-wb-m6-06-remove-a-{}-{now}",
        std::process::id()
    ));
    let dir_b = std::env::temp_dir().join(format!(
        "gpui-wb-m6-06-remove-b-{}-{now}",
        std::process::id()
    ));
    let ws_b_dir = dir_b.join("ws-shared");
    std::fs::create_dir_all(&ws_b_dir).unwrap();

    let cfg = CoreRuntimeConfig {
        allow_loopback_peer_for_test: true,
        ..CoreRuntimeConfig::default()
    };
    let host_a = CoreRuntime::spawn_file(dir_a.join("a.db"), cfg.clone());
    let host_b = CoreRuntime::spawn_file(dir_b.join("b.db"), cfg);
    let mut guard_a = EventSeqGuard::new();
    let mut guard_b = EventSeqGuard::new();

    // Start peer servers on loopback ephemeral ports.
    let addr_loopback: SocketAddr = "127.0.0.1:0".parse().unwrap();
    host_a
        .try_send(UiCommand::StartPeerServer {
            addr: addr_loopback,
            allow_loopback_for_test: true,
        })
        .unwrap();
    let (host_a_id, listen_a) = loop {
        if let CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } = wait_event(&host_a, &mut guard_a).event
        {
            break (host_id, listen_addr);
        }
    };

    host_b
        .try_send(UiCommand::StartPeerServer {
            addr: addr_loopback,
            allow_loopback_for_test: true,
        })
        .unwrap();
    let (host_b_id, listen_b) = loop {
        if let CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } = wait_event(&host_b, &mut guard_b).event
        {
            break (host_id, listen_addr);
        }
    };

    // Mutual pairing via one-time pairing codes.
    host_a
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Host-A".into(),
            endpoints: vec![listen_a],
            relay_url: None,
            ttl_ms: None,
        })
        .unwrap();
    let code_a = loop {
        if let CoreEvent::PairingCodeGenerated(issued) = wait_event(&host_a, &mut guard_a).event
        {
            break issued.code;
        }
    };

    host_b
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Host-B".into(),
            endpoints: vec![listen_b],
            relay_url: None,
            ttl_ms: None,
        })
        .unwrap();
    let code_b = loop {
        if let CoreEvent::PairingCodeGenerated(issued) = wait_event(&host_b, &mut guard_b).event
        {
            break issued.code;
        }
    };

    host_a
        .try_send(UiCommand::ConsumePairingCode { code: code_b })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_a, &mut guard_a).event,
            CoreEvent::PeerPaired { .. }
        ) {
            break;
        }
    }
    host_b
        .try_send(UiCommand::ConsumePairingCode { code: code_a })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_b, &mut guard_b).event,
            CoreEvent::PeerPaired { .. }
        ) {
            break;
        }
    }
    assert_eq!(host_a.peer_trust_store().active_count(), 1);
    assert_eq!(host_b.peer_trust_store().active_count(), 1);

    // Open & share workspace on B, create thread with one assistant item.
    host_b
        .try_send(UiCommand::OpenWorkspace {
            path: ws_b_dir.to_string_lossy().to_string(),
        })
        .unwrap();
    let project_b = loop {
        if let CoreEvent::WorkspaceOpened { project, .. } =
            wait_event(&host_b, &mut guard_b).event
        {
            break project;
        }
    };
    host_b
        .try_send(UiCommand::SetSharedWorkspaceEnabled {
            project_id: project_b.id.clone(),
            shared_workspace_id: Some("sws-b-remove-test".into()),
            enabled: true,
        })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_b, &mut guard_b).event,
            CoreEvent::SharedWorkspaceUpdated { .. }
        ) {
            break;
        }
    }
    grant_peer_test_access(&host_b, &mut guard_b, &host_a_id, &["sws-b-remove-test"]);
    host_b
        .try_send(UiCommand::CreateThread {
            workspace_id: project_b.id.clone(),
            title: "B 端共享会话".into(),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: Some("gpt-5.4".into()),
            thinking_level: None,
        })
        .unwrap();
    let thr_b = loop {
        if let CoreEvent::ThreadCreated { thread, .. } = wait_event(&host_b, &mut guard_b).event
        {
            break thread;
        }
    };
    host_b
        .try_send(UiCommand::AppendTranscriptItem {
            thread_id: thr_b.id.clone(),
            item: Box::new(TranscriptItem::assistant(
                "b-msg-1",
                "这是来自远端主机 B 的最终结论。",
                "刚刚",
                false,
            )),
        })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_b, &mut guard_b).event,
            CoreEvent::TranscriptItemAppended { .. }
        ) {
            break;
        }
    }

    // Open remote thread on A -> verifies live subscription & cached item count > 0.
    host_a
        .try_send(UiCommand::OpenRemoteThread {
            host_id: host_b_id.clone(),
            thread_id: thr_b.id.clone(),
            shared_workspace_id: Some("sws-b-remove-test".into()),
            tail_limit: 20,
            stream_queue_capacity: None,
        })
        .unwrap();
    loop {
        if let CoreEvent::RemoteThreadOpened { snapshot, .. } =
            wait_event(&host_a, &mut guard_a).event
        {
            assert_eq!(snapshot.items.len(), 1);
            break;
        }
    }
    assert_eq!(host_a.remote_view_cached_items(), 1);

    // Execute UiCommand::RemovePairedPeer on A -> must delete DB row, revoke live mTLS trust,
    // and immediately close & evict the active remote view.
    host_a
        .try_send(UiCommand::RemovePairedPeer {
            host_id: host_b_id.clone(),
        })
        .unwrap();
    let mut saw_closed = false;
    let mut saw_removed = false;
    while !(saw_closed && saw_removed) {
        match wait_event(&host_a, &mut guard_a).event {
            CoreEvent::RemoteThreadClosed { host_id, thread_id } => {
                assert_eq!(host_id, host_b_id);
                assert_eq!(thread_id, thr_b.id);
                saw_closed = true;
            }
            CoreEvent::PairedPeerRemoved { host_id, peers } => {
                assert_eq!(host_id, host_b_id);
                assert!(peers.is_empty());
                saw_removed = true;
            }
            _ => {}
        }
    }
    assert_eq!(host_a.peer_trust_store().active_count(), 0);
    assert_eq!(host_a.remote_view_cached_items(), 0);

    // Subsequent remote load to the removed peer is rejected immediately.
    host_a
        .try_send(UiCommand::LoadRemoteHostThreads {
            host_id: host_b_id.clone(),
            shared_workspace_id: None,
            search: None,
            cursor: None,
            limit: 10,
        })
        .unwrap();
    loop {
        if let CoreEvent::Error { operation, .. } = wait_event(&host_a, &mut guard_a).event {
            assert!(operation.contains(&host_b_id));
            break;
        }
    }

    host_a.shutdown_sync();
    host_b.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

#[test]
fn m6_06_remote_reference_excerpt_reads_online_and_falls_back_to_cached_view_when_offline() {
    let now = unix_epoch_ms();
    let dir_a = std::env::temp_dir().join(format!(
        "gpui-wb-m6-06-excerpt-a-{}-{now}",
        std::process::id()
    ));
    let dir_b = std::env::temp_dir().join(format!(
        "gpui-wb-m6-06-excerpt-b-{}-{now}",
        std::process::id()
    ));
    let ws_b_dir = dir_b.join("ws-excerpt");
    std::fs::create_dir_all(&ws_b_dir).unwrap();

    let cfg = CoreRuntimeConfig {
        allow_loopback_peer_for_test: true,
        ..CoreRuntimeConfig::default()
    };
    let host_a = CoreRuntime::spawn_file(dir_a.join("a.db"), cfg.clone());
    let host_b = CoreRuntime::spawn_file(dir_b.join("b.db"), cfg);
    let mut guard_a = EventSeqGuard::new();
    let mut guard_b = EventSeqGuard::new();

    let addr_loopback: SocketAddr = "127.0.0.1:0".parse().unwrap();
    host_a
        .try_send(UiCommand::StartPeerServer {
            addr: addr_loopback,
            allow_loopback_for_test: true,
        })
        .unwrap();
    let (host_a_id, listen_a) = loop {
        if let CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } = wait_event(&host_a, &mut guard_a).event
        {
            break (host_id, listen_addr);
        }
    };
    host_b
        .try_send(UiCommand::StartPeerServer {
            addr: addr_loopback,
            allow_loopback_for_test: true,
        })
        .unwrap();
    let (host_b_id, listen_b) = loop {
        if let CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } = wait_event(&host_b, &mut guard_b).event
        {
            break (host_id, listen_addr);
        }
    };

    host_a
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Host-A".into(),
            endpoints: vec![listen_a],
            relay_url: None,
            ttl_ms: None,
        })
        .unwrap();
    let code_a = loop {
        if let CoreEvent::PairingCodeGenerated(issued) = wait_event(&host_a, &mut guard_a).event
        {
            break issued.code;
        }
    };
    host_b
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Host-B".into(),
            endpoints: vec![listen_b],
            relay_url: None,
            ttl_ms: None,
        })
        .unwrap();
    let code_b = loop {
        if let CoreEvent::PairingCodeGenerated(issued) = wait_event(&host_b, &mut guard_b).event
        {
            break issued.code;
        }
    };

    host_a
        .try_send(UiCommand::ConsumePairingCode { code: code_b })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_a, &mut guard_a).event,
            CoreEvent::PeerPaired { .. }
        ) {
            break;
        }
    }
    host_b
        .try_send(UiCommand::ConsumePairingCode { code: code_a })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_b, &mut guard_b).event,
            CoreEvent::PeerPaired { .. }
        ) {
            break;
        }
    }

    host_b
        .try_send(UiCommand::OpenWorkspace {
            path: ws_b_dir.to_string_lossy().to_string(),
        })
        .unwrap();
    let project_b = loop {
        if let CoreEvent::WorkspaceOpened { project, .. } =
            wait_event(&host_b, &mut guard_b).event
        {
            break project;
        }
    };
    host_b
        .try_send(UiCommand::SetSharedWorkspaceEnabled {
            project_id: project_b.id.clone(),
            shared_workspace_id: Some("sws-b-excerpt".into()),
            enabled: true,
        })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_b, &mut guard_b).event,
            CoreEvent::SharedWorkspaceUpdated { .. }
        ) {
            break;
        }
    }
    grant_peer_test_access(&host_b, &mut guard_b, &host_a_id, &["sws-b-excerpt"]);
    host_b
        .try_send(UiCommand::CreateThread {
            workspace_id: project_b.id.clone(),
            title: "远端诊断线程".into(),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: Some("gpt-5.4".into()),
            thinking_level: None,
        })
        .unwrap();
    let thr_b = loop {
        if let CoreEvent::ThreadCreated { thread, .. } = wait_event(&host_b, &mut guard_b).event
        {
            break thread;
        }
    };
    host_b
        .try_send(UiCommand::AppendTranscriptItem {
            thread_id: thr_b.id.clone(),
            item: Box::new(TranscriptItem::assistant(
                "b-ans-1",
                "根因确认：Tailnet 监听端口被防火墙策略拦截。",
                "刚刚",
                false,
            )),
        })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_b, &mut guard_b).event,
            CoreEvent::TranscriptItemAppended { .. }
        ) {
            break;
        }
    }

    let remote_ref = ThreadReference::remote(
        host_b_id.clone(),
        thr_b.id.clone(),
        "远端诊断线程",
        HarnessKind::Codex,
    );
    assert_eq!(
        remote_ref.canonical_uri(),
        format!("thread://{}/{}", host_b_id, thr_b.id)
    );

    // 1. Online cross-host excerpt extraction succeeds via live Peer RPC read_thread.
    host_a
        .try_send(UiCommand::ExtractThreadReferenceExcerpt {
            target_draft_key: "local-thr-1".into(),
            reference: remote_ref.clone(),
            max_bytes: 512,
        })
        .unwrap();
    let online_excerpt = loop {
        if let CoreEvent::ThreadReferenceExcerptReady(ex) =
            wait_event(&host_a, &mut guard_a).event
        {
            break ex;
        }
    };
    assert!(online_excerpt.available);
    assert_eq!(online_excerpt.uri, remote_ref.canonical_uri());
    assert!(online_excerpt.excerpt.contains("Tailnet 监听端口"));
    assert!(online_excerpt.unavailable_reason.is_none());

    // 2. Open remote view to cache locally, then take Host B offline -> fallback extracts bounded excerpt from cache!
    host_a
        .try_send(UiCommand::OpenRemoteThread {
            host_id: host_b_id.clone(),
            thread_id: thr_b.id.clone(),
            shared_workspace_id: Some("sws-b-excerpt".into()),
            tail_limit: 20,
            stream_queue_capacity: None,
        })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_a, &mut guard_a).event,
            CoreEvent::RemoteThreadOpened { .. }
        ) {
            break;
        }
    }
    host_b.try_send(UiCommand::StopPeerServer).unwrap();
    std::thread::sleep(Duration::from_millis(80));

    host_a
        .try_send(UiCommand::ExtractThreadReferenceExcerpt {
            target_draft_key: "local-thr-1".into(),
            reference: remote_ref.clone(),
            max_bytes: 64,
        })
        .unwrap();
    let offline_cached = loop {
        if let CoreEvent::ThreadReferenceExcerptReady(ex) =
            wait_event(&host_a, &mut guard_a).event
        {
            break ex;
        }
    };
    assert!(offline_cached.available);
    assert!(offline_cached.byte_len <= 64);
    assert!(offline_cached.excerpt.contains("根因确认"));
    assert!(
        offline_cached
            .unavailable_reason
            .as_deref()
            .is_some_and(|r| r.contains("本地缓存"))
    );

    // 3. Close cached remote view while B is still offline -> friendly unavailable notice.
    host_a.try_send(UiCommand::CloseRemoteThread).unwrap();
    loop {
        if matches!(
            wait_event(&host_a, &mut guard_a).event,
            CoreEvent::RemoteThreadClosed { .. }
        ) {
            break;
        }
    }
    host_a
        .try_send(UiCommand::ExtractThreadReferenceExcerpt {
            target_draft_key: "local-thr-1".into(),
            reference: remote_ref,
            max_bytes: 512,
        })
        .unwrap();
    let offline_empty = loop {
        if let CoreEvent::ThreadReferenceExcerptReady(ex) =
            wait_event(&host_a, &mut guard_a).event
        {
            break ex;
        }
    };
    assert!(!offline_empty.available);
    assert!(
        offline_empty
            .unavailable_reason
            .as_deref()
            .is_some_and(|r| r.contains("离线"))
    );

    host_a.shutdown_sync();
    host_b.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

#[test]
fn m6_06_send_remote_thread_prompt_rewrites_local_reference_to_cross_host_uri() {
    let now = unix_epoch_ms();
    let dir_a = std::env::temp_dir().join(format!(
        "gpui-wb-m6-06-send-a-{}-{now}",
        std::process::id()
    ));
    let dir_b = std::env::temp_dir().join(format!(
        "gpui-wb-m6-06-send-b-{}-{now}",
        std::process::id()
    ));
    let ws_b_dir = dir_b.join("ws-send");
    std::fs::create_dir_all(&ws_b_dir).unwrap();

    let cfg = CoreRuntimeConfig {
        allow_loopback_peer_for_test: true,
        ..CoreRuntimeConfig::default()
    };
    let host_a = CoreRuntime::spawn_file(dir_a.join("a.db"), cfg.clone());
    let host_b = CoreRuntime::spawn_file(dir_b.join("b.db"), cfg);
    let mut guard_a = EventSeqGuard::new();
    let mut guard_b = EventSeqGuard::new();

    let addr_loopback: SocketAddr = "127.0.0.1:0".parse().unwrap();
    host_a
        .try_send(UiCommand::StartPeerServer {
            addr: addr_loopback,
            allow_loopback_for_test: true,
        })
        .unwrap();
    let (host_a_id, listen_a) = loop {
        if let CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } = wait_event(&host_a, &mut guard_a).event
        {
            break (host_id, listen_addr);
        }
    };
    host_b
        .try_send(UiCommand::StartPeerServer {
            addr: addr_loopback,
            allow_loopback_for_test: true,
        })
        .unwrap();
    let (host_b_id, listen_b) = loop {
        if let CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } = wait_event(&host_b, &mut guard_b).event
        {
            break (host_id, listen_addr);
        }
    };

    host_a
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Host-A".into(),
            endpoints: vec![listen_a],
            relay_url: None,
            ttl_ms: None,
        })
        .unwrap();
    let code_a = loop {
        if let CoreEvent::PairingCodeGenerated(issued) = wait_event(&host_a, &mut guard_a).event
        {
            break issued.code;
        }
    };
    host_b
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Host-B".into(),
            endpoints: vec![listen_b],
            relay_url: None,
            ttl_ms: None,
        })
        .unwrap();
    let code_b = loop {
        if let CoreEvent::PairingCodeGenerated(issued) = wait_event(&host_b, &mut guard_b).event
        {
            break issued.code;
        }
    };

    host_a
        .try_send(UiCommand::ConsumePairingCode { code: code_b })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_a, &mut guard_a).event,
            CoreEvent::PeerPaired { .. }
        ) {
            break;
        }
    }
    host_b
        .try_send(UiCommand::ConsumePairingCode { code: code_a })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_b, &mut guard_b).event,
            CoreEvent::PeerPaired { .. }
        ) {
            break;
        }
    }

    host_b
        .try_send(UiCommand::OpenWorkspace {
            path: ws_b_dir.to_string_lossy().to_string(),
        })
        .unwrap();
    let project_b = loop {
        if let CoreEvent::WorkspaceOpened { project, .. } =
            wait_event(&host_b, &mut guard_b).event
        {
            break project;
        }
    };
    host_b
        .try_send(UiCommand::SetSharedWorkspaceEnabled {
            project_id: project_b.id.clone(),
            shared_workspace_id: Some("sws-b-send".into()),
            enabled: true,
        })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_b, &mut guard_b).event,
            CoreEvent::SharedWorkspaceUpdated { .. }
        ) {
            break;
        }
    }
    grant_peer_test_access(&host_b, &mut guard_b, &host_a_id, &["sws-b-send"]);
    host_b
        .try_send(UiCommand::CreateThread {
            workspace_id: project_b.id.clone(),
            title: "B 端收件会话".into(),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: Some("gpt-5.4".into()),
            thinking_level: None,
        })
        .unwrap();
    let thr_b = loop {
        if let CoreEvent::ThreadCreated { thread, .. } = wait_event(&host_b, &mut guard_b).event
        {
            break thread;
        }
    };

    // Save a versioned remote draft on A before sending.
    let draft_key = format!("remote::{host_b_id}::{}", thr_b.id);
    let local_ref = ThreadReference::local("local-thr-9", "本机排查记录", HarnessKind::Codex);
    host_a
        .try_send(UiCommand::SaveDraft {
            payload: DraftPayload {
                draft_key: draft_key.clone(),
                text: "请结合本机排查记录继续分析".into(),
                version: 3,
                references: vec![local_ref.clone()],
                annotations: Vec::new(),
                images: Vec::new(),
                files: Vec::new(),
            },
        })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_a, &mut guard_a).event,
            CoreEvent::DraftSaved { .. }
        ) {
            break;
        }
    }

    host_a
        .try_send(UiCommand::SendRemoteThreadPrompt {
            host_id: host_b_id.clone(),
            thread_id: thr_b.id.clone(),
            shared_workspace_id: Some("sws-b-send".into()),
            content: "请结合本机排查记录继续分析".into(),
            references: vec![local_ref],
            draft_key: draft_key.clone(),
            draft_version: 3,
        })
        .unwrap();

    loop {
        if let CoreEvent::RemotePromptSubmitted {
            host_id,
            thread_id,
            draft_key: dk,
            draft_version,
        } = wait_event(&host_a, &mut guard_a).event
        {
            assert_eq!(host_id, host_b_id);
            assert_eq!(thread_id, thr_b.id);
            assert_eq!(dk, draft_key);
            assert_eq!(draft_version, 3);
            break;
        }
    }

    // Verify Host B's transcript received the canonical cross-host URI `thread://<host_a_id>/local-thr-9`.
    let expected_uri = format!("thread://{host_a_id}/local-thr-9");
    let received_content = loop {
        if let CoreEvent::PromptSubmitted { user_item, .. } =
            wait_event(&host_b, &mut guard_b).event
            && let TranscriptItem::UserMessage { content, .. } = user_item.item
        {
            break content;
        }
    };
    assert!(
        received_content.contains(&expected_uri),
        "expected remote prompt to contain canonical cross-host URI '{expected_uri}', got: {received_content}"
    );

    host_a.shutdown_sync();
    host_b.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

#[test]
fn v3_04_and_v3_05_peer_rpc_delegate_model_thinking_conflict_and_pinned_thread_read_anti_drift() {
    let now = unix_epoch_ms();
    let dir_a = std::env::temp_dir().join(format!(
        "gpui-wb-v3-peer-a-{}-{now}",
        std::process::id()
    ));
    let dir_b = std::env::temp_dir().join(format!(
        "gpui-wb-v3-peer-b-{}-{now}",
        std::process::id()
    ));
    let ws_a_dir = dir_a.join("ws-a");
    let ws_b_dir = dir_b.join("ws-b");
    std::fs::create_dir_all(&ws_a_dir).unwrap();
    std::fs::create_dir_all(&ws_b_dir).unwrap();

    let cfg = CoreRuntimeConfig {
        allow_loopback_peer_for_test: true,
        ..CoreRuntimeConfig::default()
    };
    let db_b_path = dir_b.join("b.db");
    let host_a = CoreRuntime::spawn_file(dir_a.join("a.db"), cfg.clone());
    let host_b = CoreRuntime::spawn_file(db_b_path.clone(), cfg);
    let mut guard_a = EventSeqGuard::new();
    let mut guard_b = EventSeqGuard::new();

    let addr_loopback: SocketAddr = "127.0.0.1:0".parse().unwrap();
    host_a
        .try_send(UiCommand::StartPeerServer {
            addr: addr_loopback,
            allow_loopback_for_test: true,
        })
        .unwrap();
    let (host_a_id, listen_a) = loop {
        if let CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } = wait_event(&host_a, &mut guard_a).event
        {
            break (host_id, listen_addr);
        }
    };
    host_b
        .try_send(UiCommand::StartPeerServer {
            addr: addr_loopback,
            allow_loopback_for_test: true,
        })
        .unwrap();
    let (host_b_id, listen_b) = loop {
        if let CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } = wait_event(&host_b, &mut guard_b).event
        {
            break (host_id, listen_addr);
        }
    };

    host_a
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Host-A".into(),
            endpoints: vec![listen_a],
            relay_url: None,
            ttl_ms: None,
        })
        .unwrap();
    let code_a = loop {
        if let CoreEvent::PairingCodeGenerated(issued) = wait_event(&host_a, &mut guard_a).event {
            break issued.code;
        }
    };
    host_b
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Host-B".into(),
            endpoints: vec![listen_b.clone()],
            relay_url: None,
            ttl_ms: None,
        })
        .unwrap();
    let code_b = loop {
        if let CoreEvent::PairingCodeGenerated(issued) = wait_event(&host_b, &mut guard_b).event {
            break issued.code;
        }
    };

    host_a
        .try_send(UiCommand::ConsumePairingCode { code: code_b })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_a, &mut guard_a).event,
            CoreEvent::PeerPaired { .. }
        ) {
            break;
        }
    }
    host_b
        .try_send(UiCommand::ConsumePairingCode { code: code_a })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_b, &mut guard_b).event,
            CoreEvent::PeerPaired { .. }
        ) {
            break;
        }
    }

    host_a
        .try_send(UiCommand::OpenWorkspace {
            path: ws_a_dir.to_string_lossy().to_string(),
        })
        .unwrap();
    let project_a = loop {
        if let CoreEvent::WorkspaceOpened { project, .. } = wait_event(&host_a, &mut guard_a).event
        {
            break project;
        }
    };
    host_a
        .try_send(UiCommand::CreateThread {
            workspace_id: project_a.id.clone(),
            title: "A 端父会话".into(),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: None,
            thinking_level: None,
        })
        .unwrap();
    let parent_a = loop {
        if let CoreEvent::ThreadCreated { thread, .. } = wait_event(&host_a, &mut guard_a).event {
            break thread;
        }
    };

    host_b
        .try_send(UiCommand::OpenWorkspace {
            path: ws_b_dir.to_string_lossy().to_string(),
        })
        .unwrap();
    let project_b = loop {
        if let CoreEvent::WorkspaceOpened { project, .. } = wait_event(&host_b, &mut guard_b).event
        {
            break project;
        }
    };
    host_b
        .try_send(UiCommand::SetSharedWorkspaceEnabled {
            project_id: project_b.id.clone(),
            shared_workspace_id: Some("sws-v3-peer".into()),
            enabled: true,
        })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_b, &mut guard_b).event,
            CoreEvent::SharedWorkspaceUpdated { .. }
        ) {
            break;
        }
    }
    grant_peer_test_access(&host_b, &mut guard_b, &host_a_id, &["sws-v3-peer"]);

    let call_tool = |handle: &CoreHandle,
                     caller_tid: &str,
                     command: SessionControlCommand,
                     arguments: serde_json::Value|
     -> SessionToolReply {
        match handle
            .control()
            .call(
                ControlRequest::ExecuteSessionTool {
                    caller_thread_id: caller_tid.to_string(),
                    harness: HarnessKind::Codex,
                    caller_principal: format!("codex:{caller_tid}"),
                    command,
                    arguments,
                },
                Duration::from_secs(10),
            )
            .expect("call ExecuteSessionTool")
        {
            ControlResponse::SessionToolResult(reply) => reply,
            other => panic!("expected SessionToolResult, got {other:?}"),
        }
    };

    // --- V3-04: Remote delegate_start forwards model_id & thinking_level to Host B ---
    let del_ok = call_tool(
        &host_a,
        &parent_a.id,
        SessionControlCommand::DelegateStart,
        serde_json::json!({
            "request_id": "req-v304-remote-1",
            "prompt": "remote v3-04 task",
            "harness": "codex",
            "workspace_id": "sws-v3-peer",
            "target_host_id": host_b_id,
            "model_id": "gpt-5.3-codex",
            "thinking_level": "max"
        }),
    );
    assert!(del_ok.ok, "remote delegate_start failed: {:?}", del_ok.body);
    let child_b_id = del_ok.body["remote_child_thread_id"]
        .as_str()
        .expect("remote_child_thread_id")
        .to_string();

    // Verify Host B persisted `model_id` and `thinking_level` on the created child thread.
    let child_b_meta = loop {
        if let CoreEvent::PromptSubmitted { thread, .. } = wait_event(&host_b, &mut guard_b).event
            && thread.id == child_b_id
        {
            break thread;
        }
    };
    assert_eq!(child_b_meta.model_id.as_deref(), Some("gpt-5.3-codex"));
    assert_eq!(child_b_meta.thinking_level, Some(ThinkingLevel::Max));

    // Same request_id with DIFFERENT model_id MUST return 409 Conflict (both locally and over Peer RPC).
    let del_conflict_model = call_tool(
        &host_a,
        &parent_a.id,
        SessionControlCommand::DelegateStart,
        serde_json::json!({
            "request_id": "req-v304-remote-1",
            "prompt": "remote v3-04 task",
            "harness": "codex",
            "workspace_id": "sws-v3-peer",
            "target_host_id": host_b_id,
            "model_id": "gpt-5.2-codex",
            "thinking_level": "max"
        }),
    );
    assert!(!del_conflict_model.ok);
    assert_eq!(del_conflict_model.status_code, 409);

    // Directly test Peer RPC server-side 409 conflict when payload_hash is omitted and thinking_level differs.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let connector_a = host_a.peer_mtls_connector().unwrap();
        let client = PeerRpcClient::connect_tcp(&connector_a, &host_b_id, &listen_b)
            .await
            .expect("connect A -> B");
        let conflict = client
            .delegate_start(&RemoteDelegateStartParams {
                request_id: "req-v304-remote-1".into(),
                payload_hash: None,
                shared_workspace_id: "sws-v3-peer".into(),
                harness: HarnessKind::Codex,
                prompt: "remote v3-04 task".into(),
                parent_thread_id: Some(parent_a.id.clone()),
                model_id: Some("gpt-5.3-codex".into()),
                thinking_level: Some(ThinkingLevel::Low),
                references: Vec::new(),
                watch: false,
                watch_timeout_ms: None,
                worktree_branch: None,
                worktree_base_ref: None,
            })
            .await
            .expect_err("Peer RPC delegate_start with different thinking_level must return 409");
        assert_eq!(conflict.status_code, 409);
        assert_eq!(conflict.code, "idempotency_conflict");
    });

    // --- V3-05: Remote pinned thread_read resists append and detects in-place UPDATE drift ---
    let v1_text = "REMOTE_FINAL_REPORT_V1";
    host_b
        .try_send(UiCommand::AppendTranscriptItem {
            thread_id: child_b_id.clone(),
            item: Box::new(TranscriptItem::assistant("rem-a1", v1_text, "刚刚", false)),
        })
        .unwrap();
    let pinned_seq = loop {
        if let CoreEvent::TranscriptItemAppended { thread_id, item } =
            wait_event(&host_b, &mut guard_b).event
            && thread_id == child_b_id
            && item.item.id() == "rem-a1"
        {
            break item.item_seq;
        }
    };

    // Read pinned item from Host A -> receive content_sha256.
    let remote_uri = format!("thread://{host_b_id}/{child_b_id}");
    let read_v1 = call_tool(
        &host_a,
        &parent_a.id,
        SessionControlCommand::ThreadRead,
        serde_json::json!({
            "thread_id": remote_uri,
            "at_seq": pinned_seq
        }),
    );
    assert!(read_v1.ok, "remote pinned read failed: {:?}", read_v1.body);
    assert_eq!(read_v1.body["item_seq"], pinned_seq);
    assert_eq!(read_v1.body["result"]["content"], v1_text);
    let hash_v1 = read_v1.body["content_sha256"]
        .as_str()
        .expect("remote content_sha256")
        .to_string();
    assert_eq!(hash_v1, crate::peer::sha256_hex(v1_text.as_bytes()));

    // Append a newer assistant message on Host B -> pinned read at `pinned_seq` MUST NOT drift.
    host_b
        .try_send(UiCommand::AppendTranscriptItem {
            thread_id: child_b_id.clone(),
            item: Box::new(TranscriptItem::assistant(
                "rem-a2",
                "REMOTE_NEWER_MESSAGE_V2",
                "刚刚",
                false,
            )),
        })
        .unwrap();
    let later_seq = loop {
        if let CoreEvent::TranscriptItemAppended { thread_id, item } =
            wait_event(&host_b, &mut guard_b).event
            && thread_id == child_b_id
            && item.item.id() == "rem-a2"
        {
            break item.item_seq;
        }
    };

    let read_still_pinned = call_tool(
        &host_a,
        &parent_a.id,
        SessionControlCommand::ThreadRead,
        serde_json::json!({
            "thread_id": remote_uri,
            "cursor_seq": pinned_seq,
            "expected_sha256": hash_v1
        }),
    );
    assert!(
        read_still_pinned.ok,
        "remote pinned read after append failed: {:?}",
        read_still_pinned.body
    );
    assert_eq!(read_still_pinned.body["item_seq"], pinned_seq);
    assert_eq!(read_still_pinned.body["latest_seq"], later_seq);
    assert_eq!(read_still_pinned.body["checksum_verified"], true);
    assert_eq!(read_still_pinned.body["result"]["content"], v1_text);

    // Mutate `rem-a1` in-place in Host B SQLite (same `item_seq`) -> remote read with `expected_sha256`
    // MUST return 409 `content_drift_detected`.
    {
        let mut db_b = WorkbenchDb::open(&db_b_path).expect("open Host B DB");
        let (updated, _) = db_b
            .upsert_transcript_item(
                &child_b_id,
                &TranscriptItem::assistant("rem-a1", "REMOTE_MUTATED_IN_PLACE", "刚刚", false),
                unix_epoch_ms(),
            )
            .expect("in-place update rem-a1");
        assert_eq!(updated.item_seq, pinned_seq);
    }

    let read_drifted = call_tool(
        &host_a,
        &parent_a.id,
        SessionControlCommand::ThreadRead,
        serde_json::json!({
            "thread_id": remote_uri,
            "at_seq": pinned_seq,
            "expected_sha256": hash_v1
        }),
    );
    assert!(!read_drifted.ok);
    assert_eq!(read_drifted.status_code, 409);
    assert_eq!(read_drifted.body["error"], "content_drift_detected");

    host_a.shutdown_sync();
    host_b.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

#[test]
fn wo_002_remote_list_threads_hydrates_ancestors_across_pagination_and_respects_boundaries() {
    let now = unix_epoch_ms();
    let dir_a = std::env::temp_dir().join(format!(
        "gpui-wb-wo002-lineage-a-{}-{now}",
        std::process::id()
    ));
    let dir_b = std::env::temp_dir().join(format!(
        "gpui-wb-wo002-lineage-b-{}-{now}",
        std::process::id()
    ));
    let ws_b_dir = dir_b.join("ws-shared");
    std::fs::create_dir_all(&ws_b_dir).unwrap();

    let db_b_path = dir_b.join("b.db");
    let cfg = CoreRuntimeConfig {
        allow_loopback_peer_for_test: true,
        ..CoreRuntimeConfig::default()
    };
    let host_a = CoreRuntime::spawn_file(dir_a.join("a.db"), cfg.clone());
    let host_b = CoreRuntime::spawn_file(db_b_path.clone(), cfg);
    let mut guard_a = EventSeqGuard::new();
    let mut guard_b = EventSeqGuard::new();

    let addr_loopback: SocketAddr = "127.0.0.1:0".parse().unwrap();
    host_a
        .try_send(UiCommand::StartPeerServer {
            addr: addr_loopback,
            allow_loopback_for_test: true,
        })
        .unwrap();
    let (host_a_id, listen_a) = loop {
        if let CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } = wait_event(&host_a, &mut guard_a).event
        {
            break (host_id, listen_addr);
        }
    };

    host_b
        .try_send(UiCommand::StartPeerServer {
            addr: addr_loopback,
            allow_loopback_for_test: true,
        })
        .unwrap();
    let (host_b_id, listen_b) = loop {
        if let CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } = wait_event(&host_b, &mut guard_b).event
        {
            break (host_id, listen_addr);
        }
    };

    host_a
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Host-A".into(),
            endpoints: vec![listen_a],
            relay_url: None,
            ttl_ms: None,
        })
        .unwrap();
    let code_a = loop {
        if let CoreEvent::PairingCodeGenerated(issued) = wait_event(&host_a, &mut guard_a).event
        {
            break issued.code;
        }
    };
    host_b
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Host-B".into(),
            endpoints: vec![listen_b],
            relay_url: None,
            ttl_ms: None,
        })
        .unwrap();
    let code_b = loop {
        if let CoreEvent::PairingCodeGenerated(issued) = wait_event(&host_b, &mut guard_b).event
        {
            break issued.code;
        }
    };

    host_a
        .try_send(UiCommand::ConsumePairingCode { code: code_b })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_a, &mut guard_a).event,
            CoreEvent::PeerPaired { .. }
        ) {
            break;
        }
    }
    host_b
        .try_send(UiCommand::ConsumePairingCode { code: code_a })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_b, &mut guard_b).event,
            CoreEvent::PeerPaired { .. }
        ) {
            break;
        }
    }

    host_b
        .try_send(UiCommand::OpenWorkspace {
            path: ws_b_dir.to_string_lossy().to_string(),
        })
        .unwrap();
    let ws_shared = loop {
        if let CoreEvent::WorkspaceOpened { project, .. } = wait_event(&host_b, &mut guard_b).event
        {
            break project;
        }
    };
    host_b
        .try_send(UiCommand::SetSharedWorkspaceEnabled {
            project_id: ws_shared.id.clone(),
            shared_workspace_id: Some("sws-lineage".into()),
            enabled: true,
        })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_b, &mut guard_b).event,
            CoreEvent::SharedWorkspaceUpdated { .. }
        ) {
            break;
        }
    }
    grant_peer_test_access(&host_b, &mut guard_b, &host_a_id, &["sws-lineage"]);

    // Seed a 3-level hierarchy on Host B where `grandparent` and `parent` are older than
    // the page-1 `limit = 2` cutoff, while `child` is newest, plus an archived parent whose
    // active child must NOT pull the archived parent back into the listing.
    let user_origin = SubmitOrigin::User {
        draft_key: String::new(),
        draft_version: 0,
    };
    let (gp_id, parent_id, child_id, archived_parent_id, orphan_child_id) = {
        let mut db = WorkbenchDb::open(&db_b_path).expect("open Host B DB");
        let base_ts = now - 50_000;
        let (gp, _, _) = db
            .submit_prompt(
                &ws_shared.id,
                None,
                "Grandparent Root Task",
                HarnessKind::Codex,
                Some("gpt-5.4"),
                None,
                &user_origin,
                base_ts + 1_000,
            )
            .unwrap();
        let (parent, _, _) = db
            .submit_prompt(
                &ws_shared.id,
                None,
                "Parent Subagent Task",
                HarnessKind::Codex,
                Some("gpt-5.4"),
                None,
                &SubmitOrigin::Delegation {
                    request_id: "dlg-parent".into(),
                    parent_thread_id: gp.id.clone(),
                },
                base_ts + 2_000,
            )
            .unwrap();
        let (archived_parent, _, _) = db
            .submit_prompt(
                &ws_shared.id,
                None,
                "Archived Parent Task",
                HarnessKind::Codex,
                Some("gpt-5.4"),
                None,
                &user_origin,
                base_ts + 2_500,
            )
            .unwrap();
        let _ = db
            .submit_prompt(
                &ws_shared.id,
                None,
                "Unrelated Filler 1",
                HarnessKind::Codex,
                Some("gpt-5.4"),
                None,
                &user_origin,
                base_ts + 3_000,
            )
            .unwrap();
        let (orphan_child, _, _) = db
            .submit_prompt(
                &ws_shared.id,
                None,
                "Child Of Archived Parent",
                HarnessKind::Codex,
                Some("gpt-5.4"),
                None,
                &SubmitOrigin::Delegation {
                    request_id: "dlg-orphan".into(),
                    parent_thread_id: archived_parent.id.clone(),
                },
                base_ts + 4_000,
            )
            .unwrap();
        // Archive `archived_parent` and unarchive only its child to test boundary.
        db.archive_thread_cascade(&archived_parent.id, base_ts + 4_100)
            .unwrap();
        db.unarchive_thread(&orphan_child.id, false, base_ts + 4_200)
            .unwrap();
        let (child, _, _) = db
            .submit_prompt(
                &ws_shared.id,
                None,
                "Grandchild Leaf Task",
                HarnessKind::Codex,
                Some("gpt-5.4"),
                None,
                &SubmitOrigin::Delegation {
                    request_id: "dlg-child".into(),
                    parent_thread_id: parent.id.clone(),
                },
                base_ts + 5_000,
            )
            .unwrap();
        (gp.id, parent.id, child.id, archived_parent.id, orphan_child.id)
    };

    host_a
        .try_send(UiCommand::LoadRemoteHostThreads {
            host_id: host_b_id.clone(),
            shared_workspace_id: None,
            search: None,
            cursor: None,
            limit: 2,
        })
        .unwrap();
    let page1 = loop {
        if let CoreEvent::RemoteHostThreadsLoaded(page) = wait_event(&host_a, &mut guard_a).event {
            break page;
        }
    };
    assert!(page1.has_more);
    assert!(page1.next_cursor.is_some());

    let p1_ids: Vec<&str> = page1.threads.iter().map(|t| t.thread_id.as_str()).collect();
    assert!(
        p1_ids.contains(&child_id.as_str()),
        "page1 must include newest child: {p1_ids:?}"
    );
    assert!(
        p1_ids.contains(&orphan_child_id.as_str()),
        "page1 must include active child of archived parent: {p1_ids:?}"
    );
    assert!(
        p1_ids.contains(&parent_id.as_str()),
        "page1 must hydrate missing parent across pagination cutoff: {p1_ids:?}"
    );
    assert!(
        p1_ids.contains(&gp_id.as_str()),
        "page1 must hydrate missing grandparent across pagination cutoff: {p1_ids:?}"
    );
    assert!(
        !p1_ids.contains(&archived_parent_id.as_str()),
        "archived parent must NEVER be hydrated into active remote thread listing: {p1_ids:?}"
    );

    let child_row = page1
        .threads
        .iter()
        .find(|t| t.thread_id == child_id)
        .expect("child row");
    assert_eq!(
        child_row.parent_thread_id.as_deref(),
        Some(parent_id.as_str())
    );
    let parent_row = page1
        .threads
        .iter()
        .find(|t| t.thread_id == parent_id)
        .expect("parent row");
    assert_eq!(
        parent_row.parent_thread_id.as_deref(),
        Some(gp_id.as_str())
    );

    // Loading page 2 via cursor and merging into WorkbenchStore must deduplicate cleanly.
    let mut store = crate::model::WorkbenchStore::empty_state();
    store.apply_remote_host_threads_loaded(page1.clone());

    host_a
        .try_send(UiCommand::LoadRemoteHostThreads {
            host_id: host_b_id.clone(),
            shared_workspace_id: None,
            search: None,
            cursor: page1.next_cursor.clone(),
            limit: 10,
        })
        .unwrap();
    let page2 = loop {
        if let CoreEvent::RemoteHostThreadsLoaded(page) = wait_event(&host_a, &mut guard_a).event {
            break page;
        }
    };
    store.apply_remote_host_threads_loaded(page2);
    let merged_ids: Vec<&str> = store.remote_host_states[&host_b_id]
        .threads
        .iter()
        .map(|t| t.thread_id.as_str())
        .collect();
    let unique_ids: std::collections::BTreeSet<&str> = merged_ids.iter().copied().collect();
    assert_eq!(
        merged_ids.len(),
        unique_ids.len(),
        "merging hydrated page 1 + paginated page 2 must never duplicate threads: {merged_ids:?}"
    );
    assert_eq!(
        merged_ids.len(),
        5,
        "all 5 non-archived shared threads present: {merged_ids:?}"
    );

    host_a.shutdown_sync();
    host_b.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

#[test]
fn wo_002_remote_refresh_evicts_archived_hydrated_ancestor_and_rejects_view_open() {
    let now = unix_epoch_ms();
    let dir_a = std::env::temp_dir().join(format!(
        "gpui-wb-wo002-arch-refresh-a-{}-{now}",
        std::process::id()
    ));
    let dir_b = std::env::temp_dir().join(format!(
        "gpui-wb-wo002-arch-refresh-b-{}-{now}",
        std::process::id()
    ));
    let ws_b_dir = dir_b.join("ws-shared");
    std::fs::create_dir_all(&ws_b_dir).unwrap();

    let db_b_path = dir_b.join("b.db");
    let cfg = CoreRuntimeConfig {
        allow_loopback_peer_for_test: true,
        ..CoreRuntimeConfig::default()
    };
    let host_a = CoreRuntime::spawn_file(dir_a.join("a.db"), cfg.clone());
    let host_b = CoreRuntime::spawn_file(db_b_path.clone(), cfg);
    let mut guard_a = EventSeqGuard::new();
    let mut guard_b = EventSeqGuard::new();

    let addr_loopback: SocketAddr = "127.0.0.1:0".parse().unwrap();
    host_a
        .try_send(UiCommand::StartPeerServer {
            addr: addr_loopback,
            allow_loopback_for_test: true,
        })
        .unwrap();
    let (host_a_id, listen_a) = loop {
        if let CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } = wait_event(&host_a, &mut guard_a).event
        {
            break (host_id, listen_addr);
        }
    };
    host_b
        .try_send(UiCommand::StartPeerServer {
            addr: addr_loopback,
            allow_loopback_for_test: true,
        })
        .unwrap();
    let (host_b_id, listen_b) = loop {
        if let CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } = wait_event(&host_b, &mut guard_b).event
        {
            break (host_id, listen_addr);
        }
    };

    host_a
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Host-A".into(),
            endpoints: vec![listen_a],
            relay_url: None,
            ttl_ms: None,
        })
        .unwrap();
    let code_a = loop {
        if let CoreEvent::PairingCodeGenerated(issued) = wait_event(&host_a, &mut guard_a).event
        {
            break issued.code;
        }
    };
    host_b
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Host-B".into(),
            endpoints: vec![listen_b],
            relay_url: None,
            ttl_ms: None,
        })
        .unwrap();
    let code_b = loop {
        if let CoreEvent::PairingCodeGenerated(issued) = wait_event(&host_b, &mut guard_b).event
        {
            break issued.code;
        }
    };
    host_a
        .try_send(UiCommand::ConsumePairingCode { code: code_b })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_a, &mut guard_a).event,
            CoreEvent::PeerPaired { .. }
        ) {
            break;
        }
    }
    host_b
        .try_send(UiCommand::ConsumePairingCode { code: code_a })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_b, &mut guard_b).event,
            CoreEvent::PeerPaired { .. }
        ) {
            break;
        }
    }

    host_b
        .try_send(UiCommand::OpenWorkspace {
            path: ws_b_dir.to_string_lossy().to_string(),
        })
        .unwrap();
    let ws_shared = loop {
        if let CoreEvent::WorkspaceOpened { project, .. } = wait_event(&host_b, &mut guard_b).event
        {
            break project;
        }
    };
    host_b
        .try_send(UiCommand::SetSharedWorkspaceEnabled {
            project_id: ws_shared.id.clone(),
            shared_workspace_id: Some("sws-arch-check".into()),
            enabled: true,
        })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_b, &mut guard_b).event,
            CoreEvent::SharedWorkspaceUpdated { .. }
        ) {
            break;
        }
    }
    grant_peer_test_access(&host_b, &mut guard_b, &host_a_id, &["sws-arch-check"]);

    // Seed old parent P, 2 fillers, and newest child C so page 1 (limit=2) has `has_more = true`
    // and hydrates P into page 1.
    let user_origin = SubmitOrigin::User {
        draft_key: String::new(),
        draft_version: 0,
    };
    let (parent_id, child_id) = {
        let mut db = WorkbenchDb::open(&db_b_path).expect("open Host B DB");
        let base_ts = now - 30_000;
        let (parent, _, _) = db
            .submit_prompt(
                &ws_shared.id,
                None,
                "Old Parent P",
                HarnessKind::Codex,
                Some("gpt-5.4"),
                None,
                &user_origin,
                base_ts + 1_000,
            )
            .unwrap();
        let _ = db
            .submit_prompt(
                &ws_shared.id,
                None,
                "Filler 1",
                HarnessKind::Codex,
                Some("gpt-5.4"),
                None,
                &user_origin,
                base_ts + 2_000,
            )
            .unwrap();
        let _ = db
            .submit_prompt(
                &ws_shared.id,
                None,
                "Filler 2",
                HarnessKind::Codex,
                Some("gpt-5.4"),
                None,
                &user_origin,
                base_ts + 3_000,
            )
            .unwrap();
        let (child, _, _) = db
            .submit_prompt(
                &ws_shared.id,
                None,
                "Newest Child C",
                HarnessKind::Codex,
                Some("gpt-5.4"),
                None,
                &SubmitOrigin::Delegation {
                    request_id: "dlg-c".into(),
                    parent_thread_id: parent.id.clone(),
                },
                base_ts + 4_000,
            )
            .unwrap();
        (parent.id, child.id)
    };

    // 1. Initial head page load (limit = 2, never loaded page 2) -> hydrates P alongside C.
    host_a
        .try_send(UiCommand::LoadRemoteHostThreads {
            host_id: host_b_id.clone(),
            shared_workspace_id: None,
            search: None,
            cursor: None,
            limit: 2,
        })
        .unwrap();
    let page1 = loop {
        if let CoreEvent::RemoteHostThreadsLoaded(page) = wait_event(&host_a, &mut guard_a).event {
            break page;
        }
    };
    assert!(page1.has_more);
    assert!(page1.threads.iter().any(|t| t.thread_id == parent_id));
    assert!(page1.threads.iter().any(|t| t.thread_id == child_id));

    let mut store = crate::model::WorkbenchStore::empty_state();
    store.apply_remote_host_threads_loaded(page1);
    assert!(
        store.remote_host_states[&host_b_id]
            .threads
            .iter()
            .any(|t| t.thread_id == parent_id)
    );

    // 2. Remote archives P + subtree, then restores only C.
    {
        let mut db = WorkbenchDb::open(&db_b_path).expect("open Host B DB");
        db.archive_thread_cascade(&parent_id, now - 1_000).unwrap();
        db.unarchive_thread(&child_id, false, now - 500).unwrap();
    }

    // 3. Head refresh (cursor = None, limit = 2, has_more = true) -> server excludes archived P
    //    AND client WorkbenchStore MUST evict stale P instead of keeping it as `preserved_tail`.
    host_a
        .try_send(UiCommand::LoadRemoteHostThreads {
            host_id: host_b_id.clone(),
            shared_workspace_id: None,
            search: None,
            cursor: None,
            limit: 2,
        })
        .unwrap();
    let refreshed = loop {
        if let CoreEvent::RemoteHostThreadsLoaded(page) = wait_event(&host_a, &mut guard_a).event {
            break page;
        }
    };
    assert!(refreshed.has_more);
    assert!(
        !refreshed.threads.iter().any(|t| t.thread_id == parent_id),
        "server must not return archived parent P on refresh"
    );
    store.apply_remote_host_threads_loaded(refreshed);
    assert!(
        !store.remote_host_states[&host_b_id]
            .threads
            .iter()
            .any(|t| t.thread_id == parent_id),
        "client head refresh without pagination must evict archived hydrated ancestor P"
    );
    assert!(
        store.remote_host_states[&host_b_id]
            .threads
            .iter()
            .any(|t| t.thread_id == child_id)
    );

    // 4. Attempting to open archived remote parent P directly MUST be rejected by authorization.
    host_a
        .try_send(UiCommand::OpenRemoteThread {
            host_id: host_b_id.clone(),
            thread_id: parent_id.clone(),
            shared_workspace_id: Some("sws-arch-check".into()),
            tail_limit: 20,
            stream_queue_capacity: None,
        })
        .unwrap();
    loop {
        match wait_event(&host_a, &mut guard_a).event {
            CoreEvent::RemoteThreadOpened { thread, .. } if thread.thread_id == parent_id => {
                panic!("archived remote thread must NEVER be authorized for view subscription");
            }
            CoreEvent::Error { operation, message }
                if operation.contains(&parent_id) =>
            {
                assert!(
                    message.contains("not_found")
                        || message.contains("thread_archived")
                        || message.contains("archived"),
                    "expected archive/not_found rejection error, got: {message}"
                );
                break;
            }
            _ => {}
        }
    }

    host_a.shutdown_sync();
    host_b.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

#[test]
fn wo014_open_remote_thread_backfills_tail_to_latest_user_prompt() {
    let now = unix_epoch_ms();
    let dir_a = std::env::temp_dir().join(format!(
        "gpui-wb-wo014-remote-a-{}-{now}",
        std::process::id()
    ));
    let dir_b = std::env::temp_dir().join(format!(
        "gpui-wb-wo014-remote-b-{}-{now}",
        std::process::id()
    ));
    let ws_b_dir = dir_b.join("ws-shared");
    std::fs::create_dir_all(&ws_b_dir).unwrap();

    let db_b_path = dir_b.join("b.db");
    let cfg = CoreRuntimeConfig {
        allow_loopback_peer_for_test: true,
        ..CoreRuntimeConfig::default()
    };
    let host_a = CoreRuntime::spawn_file(dir_a.join("a.db"), cfg.clone());
    let host_b = CoreRuntime::spawn_file(db_b_path.clone(), cfg);
    let mut guard_a = EventSeqGuard::new();
    let mut guard_b = EventSeqGuard::new();

    let addr_loopback: SocketAddr = "127.0.0.1:0".parse().unwrap();
    host_a
        .try_send(UiCommand::StartPeerServer {
            addr: addr_loopback,
            allow_loopback_for_test: true,
        })
        .unwrap();
    let (host_a_id, listen_a) = loop {
        if let CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } = wait_event(&host_a, &mut guard_a).event
        {
            break (host_id, listen_addr);
        }
    };
    host_b
        .try_send(UiCommand::StartPeerServer {
            addr: addr_loopback,
            allow_loopback_for_test: true,
        })
        .unwrap();
    let (host_b_id, listen_b) = loop {
        if let CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } = wait_event(&host_b, &mut guard_b).event
        {
            break (host_id, listen_addr);
        }
    };

    host_a
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Host-A".into(),
            endpoints: vec![listen_a],
            relay_url: None,
            ttl_ms: None,
        })
        .unwrap();
    let code_a = loop {
        if let CoreEvent::PairingCodeGenerated(issued) = wait_event(&host_a, &mut guard_a).event
        {
            break issued.code;
        }
    };
    host_b
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Host-B".into(),
            endpoints: vec![listen_b],
            relay_url: None,
            ttl_ms: None,
        })
        .unwrap();
    let code_b = loop {
        if let CoreEvent::PairingCodeGenerated(issued) = wait_event(&host_b, &mut guard_b).event
        {
            break issued.code;
        }
    };
    host_a
        .try_send(UiCommand::ConsumePairingCode { code: code_b })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_a, &mut guard_a).event,
            CoreEvent::PeerPaired { .. }
        ) {
            break;
        }
    }
    host_b
        .try_send(UiCommand::ConsumePairingCode { code: code_a })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_b, &mut guard_b).event,
            CoreEvent::PeerPaired { .. }
        ) {
            break;
        }
    }

    host_b
        .try_send(UiCommand::OpenWorkspace {
            path: ws_b_dir.to_string_lossy().to_string(),
        })
        .unwrap();
    let ws_shared = loop {
        if let CoreEvent::WorkspaceOpened { project, .. } = wait_event(&host_b, &mut guard_b).event
        {
            break project;
        }
    };
    host_b
        .try_send(UiCommand::SetSharedWorkspaceEnabled {
            project_id: ws_shared.id.clone(),
            shared_workspace_id: Some("sws-wo014".into()),
            enabled: true,
        })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_b, &mut guard_b).event,
            CoreEvent::SharedWorkspaceUpdated { .. }
        ) {
            break;
        }
    }
    grant_peer_test_access(&host_b, &mut guard_b, &host_a_id, &["sws-wo014"]);

    // Seed remote thread on Host B: seq 1..=6 older history, seq 7 latest user prompt,
    // seq 8..=59 (52 tool calls), seq 60 final assistant reply.
    let remote_tid = {
        let mut db = WorkbenchDb::open(&db_b_path).expect("open Host B DB");
        let thr = db
            .create_thread(
                &ws_shared.id,
                "远端多工具冷会话",
                HarnessKind::Codex,
                Some("gpt-5.4"),
                None,
                None,
                now - 10_000,
            )
            .unwrap();
        let mut items = Vec::new();
        for i in 1..=3 {
            items.push(TranscriptItem::user(
                format!("r-old-u-{i}"),
                format!("远端旧提问 #{i}"),
                "09:00",
            ));
            items.push(TranscriptItem::assistant(
                format!("r-old-a-{i}"),
                format!("远端旧回答 #{i}"),
                "09:01",
                false,
            ));
        }
        items.push(TranscriptItem::user(
            "r-latest-user-7",
            "远端主会话任务：排查高负载编译",
            "09:10",
        ));
        for i in 1..=52 {
            items.push(TranscriptItem::tool_call(ToolCallRecord {
                id: format!("r-tool-{i:02}"),
                category: crate::theme::ToolCategory::Exec,
                tool_name: "bash".into(),
                summary: format!("远端工具 #{i}"),
                status: ToolStatus::Succeeded,
                line_count: Some(1),
                duration_ms: Some(12),
                payload: ToolPayload::Command {
                    command: format!("remote-step {i}"),
                    output: String::new(),
                    exit_code: Some(0),
                    cwd: None,
                },
                expanded: false,
            }));
        }
        items.push(TranscriptItem::assistant(
            "r-final-60",
            "远端排查已完成。",
            "09:15",
            false,
        ));
        db.append_transcript_items_batch(&thr.id, &items, now - 5_000)
            .unwrap();
        thr.id
    };

    host_a
        .try_send(UiCommand::OpenRemoteThread {
            host_id: host_b_id.clone(),
            thread_id: remote_tid.clone(),
            shared_workspace_id: Some("sws-wo014".into()),
            tail_limit: 40,
            stream_queue_capacity: None,
        })
        .unwrap();

    let snapshot = loop {
        if let CoreEvent::RemoteThreadOpened {
            host_id,
            thread,
            snapshot,
            ..
        } = wait_event(&host_a, &mut guard_a).event
            && host_id == host_b_id
            && thread.thread_id == remote_tid
        {
            break snapshot;
        }
    };

    assert_eq!(snapshot.total_items, 60);
    assert_eq!(snapshot.items.len(), 54);
    assert_eq!(snapshot.earliest_seq, Some(7));
    assert_eq!(snapshot.latest_seq, Some(60));
    assert!(snapshot.has_more);
    assert_eq!(snapshot.items.first().unwrap().item.id(), "r-latest-user-7");
    assert_eq!(snapshot.items.last().unwrap().item.id(), "r-final-60");

    host_a.shutdown_sync();
    host_b.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

#[test]
fn wo_018_r018_load_remote_host_threads_syncs_empty_shared_workspaces_and_preserves_pinned_remote()
{
    let now = unix_epoch_ms();
    let dir_a = std::env::temp_dir().join(format!(
        "gpui-wb-wo018-remote-ws-a-{}-{now}",
        std::process::id()
    ));
    let dir_b = std::env::temp_dir().join(format!(
        "gpui-wb-wo018-remote-ws-b-{}-{now}",
        std::process::id()
    ));
    let ws_empty_dir = dir_b.join("empty-shared-repo");
    let ws_active_dir = dir_b.join("active-shared-repo");
    std::fs::create_dir_all(&ws_empty_dir).unwrap();
    std::fs::create_dir_all(&ws_active_dir).unwrap();

    let cfg = CoreRuntimeConfig {
        allow_loopback_peer_for_test: true,
        ..CoreRuntimeConfig::default()
    };
    let host_a = CoreRuntime::spawn_file(dir_a.join("a.db"), cfg.clone());
    let host_b = CoreRuntime::spawn_file(dir_b.join("b.db"), cfg);
    let mut guard_a = EventSeqGuard::new();
    let mut guard_b = EventSeqGuard::new();

    let addr_loopback: SocketAddr = "127.0.0.1:0".parse().unwrap();
    host_a
        .try_send(UiCommand::StartPeerServer {
            addr: addr_loopback,
            allow_loopback_for_test: true,
        })
        .unwrap();
    let (host_a_id, listen_a) = loop {
        if let CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } = wait_event(&host_a, &mut guard_a).event
        {
            break (host_id, listen_addr);
        }
    };

    host_b
        .try_send(UiCommand::StartPeerServer {
            addr: addr_loopback,
            allow_loopback_for_test: true,
        })
        .unwrap();
    let (host_b_id, listen_b) = loop {
        if let CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } = wait_event(&host_b, &mut guard_b).event
        {
            break (host_id, listen_addr);
        }
    };

    // Mutual pairing.
    host_a
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Host-A".into(),
            endpoints: vec![listen_a],
            relay_url: None,
            ttl_ms: None,
        })
        .unwrap();
    let code_a = loop {
        if let CoreEvent::PairingCodeGenerated(issued) = wait_event(&host_a, &mut guard_a).event
        {
            break issued.code;
        }
    };
    host_b
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Host-B".into(),
            endpoints: vec![listen_b],
            relay_url: None,
            ttl_ms: None,
        })
        .unwrap();
    let code_b = loop {
        if let CoreEvent::PairingCodeGenerated(issued) = wait_event(&host_b, &mut guard_b).event
        {
            break issued.code;
        }
    };
    host_a
        .try_send(UiCommand::ConsumePairingCode { code: code_b })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_a, &mut guard_a).event,
            CoreEvent::PeerPaired { .. }
        ) {
            break;
        }
    }
    host_b
        .try_send(UiCommand::ConsumePairingCode { code: code_a })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_b, &mut guard_b).event,
            CoreEvent::PeerPaired { .. }
        ) {
            break;
        }
    }

    // Host B enables TWO shared workspaces: one completely empty (0 threads) and one with 3 threads.
    host_b
        .try_send(UiCommand::OpenWorkspace {
            path: ws_empty_dir.to_string_lossy().to_string(),
        })
        .unwrap();
    let empty_proj = loop {
        if let CoreEvent::WorkspaceOpened { project, .. } =
            wait_event(&host_b, &mut guard_b).event
        {
            break project;
        }
    };
    host_b
        .try_send(UiCommand::SetSharedWorkspaceEnabled {
            project_id: empty_proj.id.clone(),
            shared_workspace_id: Some("sws-empty-repo".into()),
            enabled: true,
        })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_b, &mut guard_b).event,
            CoreEvent::SharedWorkspaceUpdated { .. }
        ) {
            break;
        }
    }

    host_b
        .try_send(UiCommand::OpenWorkspace {
            path: ws_active_dir.to_string_lossy().to_string(),
        })
        .unwrap();
    let active_proj = loop {
        if let CoreEvent::WorkspaceOpened { project, .. } =
            wait_event(&host_b, &mut guard_b).event
        {
            break project;
        }
    };
    host_b
        .try_send(UiCommand::SetSharedWorkspaceEnabled {
            project_id: active_proj.id.clone(),
            shared_workspace_id: Some("sws-active-repo".into()),
            enabled: true,
        })
        .unwrap();
    loop {
        if matches!(
            wait_event(&host_b, &mut guard_b).event,
            CoreEvent::SharedWorkspaceUpdated { .. }
        ) {
            break;
        }
    }
    grant_peer_test_access(
        &host_b,
        &mut guard_b,
        &host_a_id,
        &["sws-empty-repo", "sws-active-repo"],
    );

    let mut created_ids = Vec::new();
    for title in ["远端最旧会话", "远端中间会话", "远端最新会话"] {
        host_b
            .try_send(UiCommand::CreateThread {
                workspace_id: active_proj.id.clone(),
                title: title.into(),
                harness: HarnessKind::Codex,
                native_session_id: None,
                model_id: Some("gpt-5.4".into()),
                thinking_level: None,
            })
            .unwrap();
        let tid = loop {
            if let CoreEvent::ThreadCreated { thread, .. } =
                wait_event(&host_b, &mut guard_b).event
            {
                break thread.id;
            }
        };
        created_ids.push(tid);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let oldest_tid = created_ids[0].clone();

    // Host A loads page 0 (limit=2) -> must sync BOTH shared workspaces including 0-thread `sws-empty-repo`!
    host_a
        .try_send(UiCommand::LoadRemoteHostThreads {
            host_id: host_b_id.clone(),
            shared_workspace_id: None,
            search: None,
            cursor: None,
            limit: 2,
        })
        .unwrap();
    let page0 = loop {
        if let CoreEvent::RemoteHostThreadsLoaded(page) = wait_event(&host_a, &mut guard_a).event
            && page.host_id == host_b_id
        {
            break page;
        }
    };
    assert_eq!(page0.threads.len(), 2);
    assert!(page0.has_more);
    let synced_ws = page0
        .shared_workspaces
        .as_ref()
        .expect("head load must sync remote shared_workspaces");
    assert_eq!(synced_ws.len(), 2);
    assert!(
        synced_ws
            .iter()
            .any(|w| w.shared_workspace_id == "sws-empty-repo" && w.name == "empty-shared-repo")
    );
    assert!(
        synced_ws
            .iter()
            .any(|w| w.shared_workspace_id == "sws-active-repo" && w.name == "active-shared-repo")
    );

    let mut store = crate::model::WorkbenchStore::empty_state();
    let next_cursor = page0.next_cursor.clone();
    store.apply_remote_host_threads_loaded(page0);
    assert_eq!(
        store.remote_host_states[&host_b_id].shared_workspaces.len(),
        2
    );

    // Append page 1 (containing `oldest_tid`), pin `oldest_tid`, then trigger a fresh head refresh
    // (`has_appended_pages = false`): `oldest_tid` must stay preserved while `has_more` is true!
    host_a
        .try_send(UiCommand::LoadRemoteHostThreads {
            host_id: host_b_id.clone(),
            shared_workspace_id: None,
            search: None,
            cursor: next_cursor,
            limit: 2,
        })
        .unwrap();
    let page1 = loop {
        if let CoreEvent::RemoteHostThreadsLoaded(page) = wait_event(&host_a, &mut guard_a).event
            && page.host_id == host_b_id
            && page.is_append
        {
            break page;
        }
    };
    assert!(page1.shared_workspaces.is_none());
    store.apply_remote_host_threads_loaded(page1);
    assert!(
        store.remote_host_states[&host_b_id]
            .threads
            .iter()
            .any(|t| t.thread_id == oldest_tid)
    );

    let mut pinned_remote = std::collections::BTreeSet::new();
    pinned_remote.insert((host_b_id.clone(), oldest_tid.clone()));
    store.set_pinned_remote_thread_keys(pinned_remote);
    store
        .remote_host_states
        .get_mut(&host_b_id)
        .unwrap()
        .has_appended_pages = false;

    host_a
        .try_send(UiCommand::LoadRemoteHostThreads {
            host_id: host_b_id.clone(),
            shared_workspace_id: None,
            search: None,
            cursor: None,
            limit: 2,
        })
        .unwrap();
    let refreshed_head = loop {
        if let CoreEvent::RemoteHostThreadsLoaded(page) = wait_event(&host_a, &mut guard_a).event
            && page.host_id == host_b_id
            && !page.is_append
        {
            break page;
        }
    };
    assert!(refreshed_head.has_more);
    assert!(!refreshed_head.threads.iter().any(|t| t.thread_id == oldest_tid));
    store.apply_remote_host_threads_loaded(refreshed_head);
    assert!(
        store.remote_host_states[&host_b_id]
            .threads
            .iter()
            .any(|t| t.thread_id == oldest_tid),
        "already-loaded pinned remote thread must survive unfiltered head refresh"
    );
    assert_eq!(
        store.remote_host_states[&host_b_id].shared_workspaces.len(),
        2
    );

    host_a.shutdown_sync();
    host_b.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}
