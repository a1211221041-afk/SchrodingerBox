use super::super::*;
use super::wait_event;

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
    let (_host_a_id, listen_a) = loop {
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
    host_b
        .try_send(UiCommand::CreateThread {
            workspace_id: project_b.id.clone(),
            title: "B 端共享会话".into(),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: None,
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
    let listen_a = loop {
        if let CoreEvent::PeerServerStarted { listen_addr, .. } =
            wait_event(&host_a, &mut guard_a).event
        {
            break listen_addr;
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
    host_b
        .try_send(UiCommand::CreateThread {
            workspace_id: project_b.id.clone(),
            title: "远端诊断线程".into(),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: None,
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
    host_b
        .try_send(UiCommand::CreateThread {
            workspace_id: project_b.id.clone(),
            title: "B 端收件会话".into(),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: None,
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
