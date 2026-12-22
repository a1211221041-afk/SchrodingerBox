use super::super::*;
use super::wait_event;
use crate::harness::agy_background::{
    DEFAULT_AGY_WAKE_EXPECT_TIMEOUT, DEFAULT_AGY_WAKE_POLL_INTERVAL,
};

#[test]
fn session_status_send_and_cancel_resolve_local_thread_uris() {
    let handle = CoreRuntime::spawn_in_memory(CoreRuntimeConfig {
        enable_control_pipe: false,
        ..CoreRuntimeConfig::default()
    });
    let mut guard = EventSeqGuard::new();
    handle
        .try_send(UiCommand::OpenWorkspace {
            path: r"D:\wo-085".into(),
        })
        .unwrap();
    let workspace_id = loop {
        if let CoreEvent::WorkspaceOpened { project, .. } = wait_event(&handle, &mut guard).event {
            break project.id;
        }
    };
    handle
        .try_send(UiCommand::CreateThread {
            workspace_id,
            title: "URI target".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    let id = loop {
        if let CoreEvent::ThreadCreated { thread, .. } = wait_event(&handle, &mut guard).event {
            break thread.id;
        }
    };
    let call = |command, uri: &str| {
        let response = handle
            .control()
            .call(
                ControlRequest::ExecuteSessionTool {
                    caller_thread_id: id.clone(),
                    harness: HarnessKind::Codex,
                    caller_principal: format!("codex:{id}"),
                    command,
                    arguments: serde_json::json!({"thread_id":uri, "message":"hello"}),
                },
                Duration::from_secs(5),
            )
            .unwrap();
        let ControlResponse::SessionToolResult(reply) = response else {
            panic!("expected session tool result");
        };
        reply
    };
    for uri in [
        format!("thread://{id}"),
        format!("sb://local/threads/{id}"),
        format!("workbench://local/threads/{id}"),
    ] {
        let status = call(SessionControlCommand::ThreadStatus, &uri);
        assert!(status.ok, "{:?}", status.body);
        assert_eq!(status.body["thread"]["id"], id);
        let sent = call(SessionControlCommand::ThreadSend, &uri);
        assert!(sent.ok, "{:?}", sent.body);
        assert_eq!(sent.body["thread_id"], id);
        assert!(sent.body["latest_seq"].is_i64());
        let cancelled = call(SessionControlCommand::ThreadCancel, &uri);
        assert!(cancelled.ok, "{:?}", cancelled.body);
        assert_eq!(cancelled.body["thread_id"], id);
    }
    assert_eq!(
        call(SessionControlCommand::ThreadSend, "thread://").status_code,
        400
    );
    let remote = call(
        SessionControlCommand::ThreadStatus,
        &format!("thread://remote/{id}"),
    );
    assert_eq!(remote.status_code, 501);
    handle.shutdown();
}

#[test]
fn m4_01_explicit_event_subscriptions_isolate_consumers_and_resync_after_lag() {
    let handle = CoreRuntime::spawn_in_memory(CoreRuntimeConfig::default());
    let fast_sub = handle.subscribe_events(64);
    let slow_sub = handle.subscribe_events(2);

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: r"D:\m4-sub-demo".into(),
        })
        .unwrap();
    let ws_id = loop {
        match fast_sub
            .recv_timeout(Duration::from_secs(2))
            .expect("fast_sub WorkspaceOpened")
        {
            SubscriberFrame::Event(SequencedEvent {
                event: CoreEvent::WorkspaceOpened { project, .. },
                ..
            }) => break project.id,
            _ => continue,
        }
    };

    // Emit 5 more events without draining `slow_sub` (capacity = 2) -> forces Lagged on slow_sub.
    for idx in 0..5 {
        handle
            .try_send(UiCommand::CreateThread {
                workspace_id: ws_id.clone(),
                title: format!("Sub Thread {idx}"),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                native_session_id: None,
            })
            .unwrap();
    }

    // Fast subscriber receives all 5 ThreadCreated events without competition from primary or slow_sub.
    let mut fast_created = 0usize;
    let deadline = Instant::now() + Duration::from_secs(2);
    while fast_created < 5 && Instant::now() < deadline {
        if let Some(SubscriberFrame::Event(SequencedEvent {
            event: CoreEvent::ThreadCreated { .. },
            ..
        })) = fast_sub.recv_timeout(Duration::from_millis(200))
        {
            fast_created += 1;
        }
    }
    assert_eq!(fast_created, 5);
    assert_eq!(fast_sub.lagged_from_seq(), None);

    // Primary receiver ALSO receives its own isolated copy (not stolen by fast_sub).
    let mut primary_created = 0usize;
    let deadline = Instant::now() + Duration::from_secs(2);
    while primary_created < 5 && Instant::now() < deadline {
        if let Some(SequencedEvent {
            event: CoreEvent::ThreadCreated { .. },
            ..
        }) = handle.recv_event_timeout(Duration::from_millis(200))
        {
            primary_created += 1;
        }
    }
    assert_eq!(primary_created, 5);

    // Slow subscriber observed Lagged marker and recovers cleanly after snapshot resync (`ack_resync`).
    let slow_frames = slow_sub.drain_ready();
    let missed_from_seq = slow_frames
        .iter()
        .find_map(|f| match f {
            SubscriberFrame::Lagged { missed_from_seq } => Some(*missed_from_seq),
            _ => None,
        })
        .expect("slow subscriber must receive SubscriberFrame::Lagged");
    assert!(missed_from_seq >= 3);
    assert_eq!(slow_sub.lagged_from_seq(), Some(missed_from_seq));

    slow_sub.ack_resync();
    assert_eq!(slow_sub.lagged_from_seq(), None);

    handle
        .try_send(UiCommand::SaveDraft {
            payload: DraftPayload {
                draft_key: String::new(),
                text: "after-resync".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                images: Vec::new(),
                files: Vec::new(),
                version: 1,
            },
        })
        .unwrap();
    let recovered = slow_sub
        .recv_timeout(Duration::from_secs(2))
        .expect("slow subscriber must resume events after ack_resync");
    assert!(matches!(
        recovered,
        SubscriberFrame::Event(SequencedEvent {
            event: CoreEvent::DraftSaved { .. },
            ..
        })
    ));

    handle.shutdown();
}

#[test]
fn m4_01_concurrent_codex_dispatch_and_item_tool_call_callback_zero_deadlock() {
    use std::io::{BufRead, BufReader, Write};
    use crate::delegation::{
        DelegationPhase, NativeAcceptanceEvidence, RegisterDelegationRequest,
        compute_payload_hash,
    };
    use crate::harness::{ServerRequestHandler, ServerRequestResponse};

    // Shared slot holding the `ControlClient` so the `item/tool/call` callback fired
    // while `CoreWorker` has a `turn/start` in flight can invoke `CoreWorker` over `oneshot`.
    let control_slot: Arc<Mutex<Option<ControlClient>>> = Arc::new(Mutex::new(None));
    let control_for_handler = Arc::clone(&control_slot);
    let server_saw_tool_reply = Arc::new(AtomicBool::new(false));
    let server_saw_tool_reply_srv = Arc::clone(&server_saw_tool_reply);

    let factory: CodexClientFactory = Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().expect("c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("s2c pipe");
        let control_in_cb = Arc::clone(&control_for_handler);
        let saw_reply_flag = Arc::clone(&server_saw_tool_reply_srv);

        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let mut held_turn_start_id: Option<serde_json::Value> = None;
            let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                w.write_all(s.as_bytes()).unwrap();
                w.write_all(b"\n").unwrap();
                w.flush().unwrap();
            };

            loop {
                line.clear();
                if br.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let msg: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                let method = msg.get("method").and_then(|v| v.as_str());

                match method {
                    Some("initialize") => {
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": msg["id"],
                                "result": {
                                    "userAgent": "mock-codex/0.167.0",
                                    "codexHome": "C:\\mock",
                                    "platformFamily": "windows",
                                    "platformOs": "windows"
                                }
                            }),
                        );
                    }
                    Some("thread/start") => {
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": msg["id"],
                                "result": {
                                    "thread": { "id": "codex-native-A" },
                                    "model": "gpt-6",
                                    "cwd": msg["params"]["cwd"]
                                }
                            }),
                        );
                    }
                    Some("turn/start") => {
                        // Deliberately HOLD the `turn/start` reply until the client answers our
                        // concurrent `item/tool/call` (which calls back into CoreWorker via oneshot!).
                        // In a synchronous CoreWorker this would 100% deadlock.
                        held_turn_start_id = Some(msg["id"].clone());
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": "tool-call-deadlock-probe",
                                "method": "item/tool/call",
                                "params": {
                                    "threadId": "codex-native-B",
                                    "turnId": "turn-B-1",
                                    "callId": "call-B-1",
                                    "tool": "delegate_register",
                                    "arguments": { "request_id": "req-from-tool-cb" }
                                }
                            }),
                        );
                    }
                    None if msg.get("id").and_then(|v| v.as_str())
                        == Some("tool-call-deadlock-probe") =>
                    {
                        assert_eq!(msg["result"]["status"], serde_json::json!("accepted"));
                        saw_reply_flag.store(true, Ordering::Release);
                        if let Some(turn_req_id) = held_turn_start_id.take() {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": turn_req_id,
                                    "result": {
                                        "turn": { "id": "turn-A-1", "status": "inProgress", "items": [] }
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/started",
                                    "params": {
                                        "threadId": "codex-native-A",
                                        "turn": { "id": "turn-A-1", "status": "inProgress", "items": [] }
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/completed",
                                    "params": {
                                        "threadId": "codex-native-A",
                                        "turn": { "id": "turn-A-1", "status": "completed", "items": [] },
                                        "durationMs": 50
                                    }
                                }),
                            );
                        }
                    }
                    _ => {}
                }
            }
        });

        let handler: ServerRequestHandler = Arc::new(move |_id, method, params| {
            if method == "item/tool/call" {
                let control = control_in_cb
                    .lock()
                    .unwrap()
                    .clone()
                    .expect("control client installed");
                let req_id = params["arguments"]["request_id"]
                    .as_str()
                    .unwrap_or("req-cb")
                    .to_string();
                let reg = control
                    .register_delegation(RegisterDelegationRequest {
                        caller_principal: "codex:codex-native-B".into(),
                        request_id: req_id,
                        payload_hash: compute_payload_hash("subtask-from-tool-call"),
                        parent_thread_id: None,
                        target_host_id: None,
                        workspace_id: "ws-cb".into(),
                        harness: HarnessKind::Codex,
                        worktree_branch: None,
                        worktree_base_ref: None,
                    })
                    .expect("register delegation via oneshot while turn/start is in flight");
                let del_id = reg.record().id.clone();
                control
                    .mark_delegation_dispatching(&del_id, None)
                    .expect("mark dispatching");
                control
                    .mark_delegation_accepted(
                        &del_id,
                        None,
                        NativeAcceptanceEvidence::Codex {
                            native_thread_id: "codex-native-child".into(),
                            turn_id: "turn-child-1".into(),
                            connection_generation: Some(1),
                        },
                    )
                    .expect("mark accepted");
                ServerRequestResponse::Result(serde_json::json!({
                    "status": "accepted",
                    "delegationId": del_id
                }))
            } else {
                ServerRequestResponse::Error {
                    code: -32601,
                    message: "unsupported".into(),
                    data: None,
                }
            }
        });

        Ok(CodexClient::from_io(s2c_read, c2s_write, Some(handler)))
    });

    let handle = CoreRuntime::spawn_in_memory_with_factories(
        CoreRuntimeConfig::default(),
        Some(factory),
        None,
    );
    *control_slot.lock().unwrap() = Some(handle.control().clone());

    let mut guard = EventSeqGuard::new();
    handle
        .try_send(UiCommand::OpenWorkspace {
            path: r"D:\m4-deadlock-test".into(),
        })
        .unwrap();
    let ws_id = loop {
        if let CoreEvent::WorkspaceOpened { project, .. } = wait_event(&handle, &mut guard).event
        {
            break project.id;
        }
    };

    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: None,
            content: "trigger concurrent turn/start + item/tool/call".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_completed = false;
    while Instant::now() < deadline {
        if let Some(ev) = handle.recv_event_timeout(Duration::from_millis(100)) {
            assert!(guard.accept_seq(ev.seq));
            if matches!(
                ev.event,
                CoreEvent::ThreadStateUpdated {
                    state: ThreadRunState::Completed,
                    ..
                }
            ) {
                saw_completed = true;
                break;
            }
        }
    }
    assert!(
        saw_completed,
        "turn/start must complete without deadlock while item/tool/call executes CoreWorker oneshot RPC"
    );
    assert!(server_saw_tool_reply.load(Ordering::Acquire));

    let persisted = handle
        .control()
        .get_delegation_by_key("codex:codex-native-B", "req-from-tool-cb")
        .unwrap()
        .expect("delegation registered during tool callback must be persisted");
    assert_eq!(persisted.phase, DelegationPhase::Accepted);

    handle.shutdown();
}

#[test]
fn m4_01_pending_turn_launch_guard_blocks_concurrent_relaunch_and_cancels_late_turn_on_stop() {
    use std::io::{BufRead, BufReader, Write};

    let turn_start_count = Arc::new(AtomicU64::new(0));
    let turn_interrupt_count = Arc::new(AtomicU64::new(0));
    let (release_tx, release_rx) = flume::bounded::<()>(1);
    let (turn_start_seen_tx, turn_start_seen_rx) = flume::bounded::<()>(1);

    let ts_count_srv = Arc::clone(&turn_start_count);
    let ti_count_srv = Arc::clone(&turn_interrupt_count);

    let factory: CodexClientFactory = Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().expect("c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("s2c pipe");
        let ts_count = Arc::clone(&ts_count_srv);
        let ti_count = Arc::clone(&ti_count_srv);
        let release_rx = release_rx.clone();
        let seen_tx = turn_start_seen_tx.clone();

        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                w.write_all(s.as_bytes()).unwrap();
                w.write_all(b"\n").unwrap();
                w.flush().unwrap();
            };

            loop {
                line.clear();
                if br.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let msg: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                match msg.get("method").and_then(|v| v.as_str()) {
                    Some("initialize") => {
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": msg["id"],
                                "result": {
                                    "userAgent": "mock-codex/0.167.0",
                                    "codexHome": "C:\\mock",
                                    "platformFamily": "windows",
                                    "platformOs": "windows"
                                }
                            }),
                        );
                    }
                    Some("thread/start") => {
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": msg["id"],
                                "result": {
                                    "thread": { "id": "codex-guard-native" },
                                    "model": "gpt-6",
                                    "cwd": msg["params"]["cwd"]
                                }
                            }),
                        );
                    }
                    Some("turn/start") => {
                        ts_count.fetch_add(1, Ordering::SeqCst);
                        let _ = seen_tx.try_send(());
                        // Wait until the test sends duplicate SubmitPrompt + StopTurn.
                        let _ = release_rx.recv_timeout(Duration::from_secs(5));
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": msg["id"],
                                "result": {
                                    "turn": { "id": "late-turn-1", "status": "inProgress", "items": [] }
                                }
                            }),
                        );
                    }
                    Some("turn/interrupt") => {
                        ti_count.fetch_add(1, Ordering::SeqCst);
                        send(&mut w, serde_json::json!({ "id": msg["id"], "result": {} }));
                    }
                    _ => {}
                }
            }
        });
        Ok(CodexClient::from_io(s2c_read, c2s_write, None))
    });

    let handle = CoreRuntime::spawn_in_memory_with_factories(
        CoreRuntimeConfig::default(),
        Some(factory),
        None,
    );
    let mut guard = EventSeqGuard::new();
    handle
        .try_send(UiCommand::OpenWorkspace {
            path: r"D:\m4-guard-test".into(),
        })
        .unwrap();
    let ws_id = loop {
        if let CoreEvent::WorkspaceOpened { project, .. } = wait_event(&handle, &mut guard).event
        {
            break project.id;
        }
    };

    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "first prompt".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let thread_id = loop {
        if let CoreEvent::PromptSubmitted { thread, .. } = wait_event(&handle, &mut guard).event
        {
            break thread.id;
        }
    };

    // Wait until the first `turn/start` is genuinely in flight on the mock server.
    turn_start_seen_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("first turn/start must reach mock server");

    // Second concurrent SubmitPrompt on the SAME thread must be blocked by PendingTurnLaunchGuard.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(thread_id.clone()),
            content: "concurrent duplicate prompt".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut saw_guard_notice = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Some(ev) = handle.recv_event_timeout(Duration::from_millis(100)) {
            assert!(guard.accept_seq(ev.seq));
            if let CoreEvent::TranscriptItemAppended { item, .. } = ev.event
                && let TranscriptItem::SystemNotice { content, .. } = item.item
                && content.contains("防串轮")
            {
                saw_guard_notice = true;
                break;
            }
        }
    }
    assert!(saw_guard_notice, "PendingTurnLaunchGuard must reject concurrent second turn launch");
    assert_eq!(
        turn_start_count.load(Ordering::SeqCst),
        1,
        "mock Codex must only receive 1 turn/start"
    );

    // Cancel via StopTurn before releasing the late `turn/start` reply -> orphan interrupt sent.
    handle
        .try_send(UiCommand::StopTurn {
            thread_id: thread_id.clone(),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Some(ev) = handle.recv_event_timeout(Duration::from_millis(100)) {
            assert!(guard.accept_seq(ev.seq));
            if matches!(ev.event, CoreEvent::TurnStopped { .. }) {
                break;
            }
        }
    }
    let _ = release_tx.send(());

    let deadline = Instant::now() + Duration::from_secs(3);
    while turn_interrupt_count.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        turn_interrupt_count.load(Ordering::SeqCst),
        1,
        "cancelled late turn/start must trigger orphan turn/interrupt"
    );

    handle.shutdown();
}

#[test]
fn m4_02_control_oneshot_delegation_lifecycle_and_restart_unknown_dispatch_reconciliation() {
    use crate::delegation::{
        DelegationError, DelegationListFilter, DelegationPhase, ManualRetryRequest,
        RegisterDelegationRequest, compute_payload_hash,
    };

    let dir = std::env::temp_dir().join(format!(
        "gpui_workbench_m4_02_ctrl_{}",
        WORKER_UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let db_path = dir.join("workbench.sqlite");

    // Session 1: register via oneshot ControlClient, verify 409 conflict, leave in Dispatching.
    let dispatching_id = {
        let handle = CoreRuntime::spawn_file(db_path.clone(), CoreRuntimeConfig::default());
        let ctrl = handle.control();

        let req = RegisterDelegationRequest {
            caller_principal: "agy:thr-root".into(),
            request_id: "req-restart-01".into(),
            payload_hash: compute_payload_hash("verify-crash-recovery"),
            parent_thread_id: None,
            target_host_id: None,
            workspace_id: "ws-local".into(),
            harness: HarnessKind::Agy,
            worktree_branch: None,
            worktree_base_ref: None,
        };
        let first = ctrl.register_delegation(req.clone()).expect("register ok");
        assert!(!first.is_deduplicated());
        let dup = ctrl.register_delegation(req).expect("dedup ok");
        assert!(dup.is_deduplicated());
        assert_eq!(dup.record().id, first.record().id);

        let conflict = ctrl
            .register_delegation(RegisterDelegationRequest {
                caller_principal: "agy:thr-root".into(),
                request_id: "req-restart-01".into(),
                payload_hash: compute_payload_hash("mutated-payload"),
                parent_thread_id: None,
                target_host_id: None,
                workspace_id: "ws-local".into(),
                harness: HarnessKind::Agy,
                worktree_branch: None,
                worktree_base_ref: None,
            })
            .expect_err("payload mismatch must return 409");
        assert_eq!(conflict.status_code(), 409);
        assert!(matches!(
            conflict,
            ControlError::Delegation(DelegationError::IdempotencyConflict { .. })
        ));

        let del_id = first.record().id.clone();
        let disp = ctrl
            .mark_delegation_dispatching(&del_id, None)
            .expect("mark dispatching");
        assert_eq!(disp.phase, DelegationPhase::Dispatching);

        // Simulate process exit / crash while stuck in Dispatching without native acceptance evidence.
        handle.shutdown();
        del_id
    };

    // Session 2: cold restart must automatically reconcile in-flight Dispatching -> UnknownDispatch
    // and NEVER auto-retry; only explicit operator-confirmed manual retry creates a new attempt.
    {
        let handle = CoreRuntime::spawn_file(db_path.clone(), CoreRuntimeConfig::default());
        let ctrl = handle.control();

        let rec = ctrl
            .get_delegation(&dispatching_id)
            .unwrap()
            .expect("record exists after restart");
        assert_eq!(rec.phase, DelegationPhase::UnknownDispatch);

        // Attempt to re-dispatch UnknownDispatch directly must be rejected (409).
        let err = ctrl
            .mark_delegation_dispatching(&dispatching_id, None)
            .expect_err("UnknownDispatch must never auto-redispatch");
        assert_eq!(err.status_code(), 409);

        // Explicit operator-confirmed manual retry with a new request_id creates a fresh attempt.
        let retry = ctrl
            .create_manual_retry_attempt(ManualRetryRequest {
                source_delegation_id: dispatching_id.clone(),
                new_request_id: "req-restart-01-manual-2".into(),
                confirmed_by_operator: true,
                override_payload_hash: None,
            })
            .expect("explicit manual retry succeeds");
        assert!(!retry.is_deduplicated());
        assert_eq!(retry.record().phase, DelegationPhase::Registered);

        let cancelled = ctrl
            .cancel_delegation(&retry.record().id, Some("operator aborted retry".into()))
            .expect("cancel retry ok");
        assert_eq!(cancelled.phase, DelegationPhase::Cancelled);

        let listed = ctrl
            .list_delegations(DelegationListFilter::default())
            .expect("list delegations");
        assert_eq!(listed.len(), 2);

        handle.shutdown();
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo_073_pi_agent_end_settles_delegation_after_delayed_session_file() {
    check_pi_delayed_session_file(Some("pi-073"));
}

#[test]
fn wo_073_pi_terminal_uses_bound_id_when_agent_end_omits_session_id() {
    check_pi_delayed_session_file(None);
}

fn check_pi_delayed_session_file(final_session_id: Option<&'static str>) {
    use std::io::{BufRead, BufReader, Write};

    let dir = std::env::temp_dir().join(format!(
        "gpui-wo-073-{}-{}-{}",
        std::process::id(),
        unix_epoch_ms(),
        WORKER_UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let path = dir.join("workbench.sqlite");
    let parent = {
        let mut db = WorkbenchDb::open(&path).unwrap();
        let now = unix_epoch_ms();
        let ws = db
            .open_or_create_project(&dir.to_string_lossy(), now)
            .unwrap();
        db.create_thread(&ws.id, "parent", HarnessKind::Codex, None, None, None, now)
            .unwrap()
    };
    let session_file = dir.join("pi-073.jsonl");
    let factory: PiClientFactory = Arc::new(move |_| {
        let (requests, input) = std::io::pipe().unwrap();
        let (output, mut replies) = std::io::pipe().unwrap();
        let file = session_file.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(requests).lines() {
                let req: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
                let cmd = req["type"].as_str().unwrap();
                let data = match cmd {
                    "get_state" if file.is_file() => serde_json::json!({
                        "sessionId": final_session_id, "sessionFile": file
                    }),
                    "get_state" => serde_json::json!({"sessionId": "pi-073"}),
                    _ => serde_json::json!({}),
                };
                let response = serde_json::json!({
                    "type": "response", "id": req["id"], "command": cmd, "success": true, "data": data
                });
                writeln!(replies, "{response}").unwrap();
                if cmd == "prompt" {
                    std::fs::write(
                        &file,
                        "{\"type\":\"session\",\"version\":3,\"id\":\"pi-073\"}\n",
                    )
                    .unwrap();
                    for event in [
                        serde_json::json!({"type": "agent_start"}),
                        serde_json::json!({"type": "message_update", "assistantMessageEvent": {
                            "type": "text_delta", "delta": "done"
                        }}),
                        serde_json::json!({"type": "agent_end", "stopReason": "stop"}),
                    ] {
                        writeln!(replies, "{event}").unwrap();
                    }
                }
            }
        });
        Ok(PiClient::from_io(output, input))
    });
    let handle = CoreRuntime::spawn_file_with_factories(
        path.clone(),
        CoreRuntimeConfig::default(),
        None,
        Some(factory),
    );
    let reply = handle
        .control()
        .call(
            ControlRequest::ExecuteSessionTool {
                caller_thread_id: parent.id.clone(),
                harness: HarnessKind::Codex,
                caller_principal: format!("codex:{}", parent.id),
                command: SessionControlCommand::DelegateStart,
                arguments: serde_json::json!({
                    "request_id": "wo-073", "prompt": "reply done", "harness": "pi"
                }),
            },
            Duration::from_secs(10),
        )
        .unwrap();
    let ControlResponse::SessionToolResult(reply) = reply else {
        panic!("expected DelegateStart result");
    };
    assert!(reply.ok, "{:?}", reply.body);
    let delegation = &reply.body["delegation"];
    assert_eq!(delegation["phase"], "dispatching");
    let child = delegation["child_thread_id"].as_str().unwrap();
    let mut guard = EventSeqGuard::new();
    let mut phases = Vec::new();
    let mut completed = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !completed || phases.last() != Some(&DelegationPhase::Succeeded) {
        assert!(Instant::now() < deadline, "missing settlement: {phases:?}");
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PinnedThreadsHydrated { threads } => {
                for thread in threads.iter().filter(|t| t.id == child) {
                    if thread.delegation_phase == Some(DelegationPhase::Accepted) {
                        assert_eq!(completed, final_session_id.is_none());
                    }
                    phases.push(thread.delegation_phase.unwrap());
                }
            }
            CoreEvent::ThreadStateUpdated {
                thread_id,
                state: ThreadRunState::Completed,
                ..
            } if thread_id == child => completed = true,
            _ => {}
        }
    }
    assert_eq!(
        phases,
        [DelegationPhase::Accepted, DelegationPhase::Succeeded]
    );
    handle.shutdown();

    let db = WorkbenchDb::open(&path).unwrap();
    let record = get_delegation(&db, delegation["id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(record.phase, DelegationPhase::Succeeded);
    let result = db.read_thread_result(child, 64).unwrap().result.unwrap();
    assert_eq!(result.content, "done");
    assert_eq!(record.result_cursor_seq, Some(result.item_seq));
    assert_eq!(
        record.native_acceptance,
        Some(NativeAcceptanceEvidence::Pi {
            session_id: "pi-073".into(),
            session_file: dir.join("pi-073.jsonl").to_string_lossy().into_owned(),
            rpc_command_id: None,
        })
    );
    drop(db);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn wo_065_cold_start_interrupts_watches_before_resetting_running_threads() {
    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo-065-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let path = dir.join("workbench.sqlite");
    let mut db = WorkbenchDb::open(&path).unwrap();
    let t0 = 1_700_000_000_000;
    let ws = db.open_or_create_project(r"D:\wo-065", t0).unwrap();
    let mut create = |title: &str, state: ThreadRunState| {
        let mut thread = db
            .create_thread(&ws.id, title, HarnessKind::Codex, None, None, None, t0)
            .unwrap();
        thread.state = state;
        db.upsert_thread(&thread, t0).unwrap();
        thread
    };
    let parent = create("parent", ThreadRunState::Idle);
    let done = create("done", ThreadRunState::Completed);
    let pending = create("pending", ThreadRunState::NeedsAttention);
    let running = ThreadRunState::Running {
        action_summary: "tool call".into(),
    };
    let child = create("child", running.clone());
    let standalone = create("standalone", running);
    let delegation_id = register_delegation(
        &mut db,
        &RegisterDelegationRequest {
            caller_principal: format!("codex:{}", parent.id),
            request_id: "wo-065".into(),
            payload_hash: crate::delegation::compute_payload_hash("run tool"),
            parent_thread_id: Some(parent.id.clone()),
            target_host_id: None,
            workspace_id: ws.id.clone(),
            harness: HarnessKind::Codex,
            worktree_branch: None,
            worktree_base_ref: None,
        },
        t0,
    )
    .unwrap()
    .record()
    .id
    .clone();
    let dispatch = mark_dispatching(&mut db, &delegation_id, Some(&child.id), t0).unwrap();
    assert_eq!(dispatch.phase, DelegationPhase::Dispatching);

    // UnknownDispatch alone can interrupt a watch. The standalone watch depends on Running.
    let targets = [(&child, Some(delegation_id)), (&standalone, None)];
    let watch_ids = targets.map(|(target, delegation_request_id)| {
        register_watch(
            &mut db,
            &RegisterWatchRequest {
                delegation_request_id,
                target_thread_id: target.id.clone(),
                target_host_id: None,
                notify_thread_id: parent.id.clone(),
                timeout_ms: None,
            },
            None,
            t0,
        )
        .unwrap()
        .record()
        .id
        .clone()
    });
    drop(db);

    let handle = CoreRuntime::spawn_file(path.clone(), CoreRuntimeConfig::default());
    for id in watch_ids {
        let watch = handle.control().get_watch(id).unwrap().unwrap();
        assert_eq!(watch.state, WatchState::Cancelled);
        assert_eq!(
            watch.terminal_outcome,
            Some(WatchTerminalOutcome::Interrupted)
        );
    }
    handle.shutdown();

    let db = WorkbenchDb::open(&path).unwrap();
    let read = |id: &str| {
        db.get_thread_metadata(id, unix_epoch_ms())
            .unwrap()
            .unwrap()
    };
    let child = read(&child.id);
    assert_eq!(
        child.delegation_phase,
        Some(DelegationPhase::UnknownDispatch)
    );
    for thread in [child, read(&standalone.id)] {
        assert_eq!(thread.state, ThreadRunState::Idle);
        assert!(thread.updated_at_ms > t0);
        let summary: Option<String> = db
            .conn()
            .query_row(
                "SELECT status_summary FROM threads WHERE id = ?1",
                [&thread.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(summary, None);
    }
    for original in [parent, done, pending] {
        let restored = read(&original.id);
        assert_eq!(restored.state, original.state);
        assert_eq!(restored.updated_at_ms, t0);
    }
    drop(db);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn m4_03_concurrent_dual_threads_dynamic_tools_unforgeable_caller_and_thread_read() {
    use std::io::{BufRead, BufReader, Write};

    use crate::delegation::{DelegationListFilter, DelegationPhase};

    let dir = std::env::temp_dir().join(format!(
        "gpui_workbench_m4_03_dual_{}_{}",
        std::process::id(),
        WORKER_UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let db_path = dir.join("workbench.sqlite");

    // Pre-seed a finished reference thread in SQLite for `thread_read` verification.
    let seeded_ref_thread_id = {
        let mut db = WorkbenchDb::open(&db_path).expect("open db");
        let now = unix_epoch_ms();
        let ws = db
            .open_or_create_project(r"D:\m4-03-dual", now)
            .expect("project");
        let ref_thread = db
            .create_thread(
                &ws.id,
                "参考历史会话",
                HarnessKind::Codex,
                None,
                None,
                None,
                now,
            )
            .expect("create ref thread");
        db.append_transcript_item(
            &ref_thread.id,
            &TranscriptItem::user("u-ref-1", "请总结当前构建状态", "刚刚"),
            now,
        )
        .expect("append user");
        db.append_transcript_item(
            &ref_thread.id,
            &TranscriptItem::assistant(
                "a-ref-final",
                "构建全绿，137 项单测通过。",
                "刚刚",
                false,
            ),
            now + 1,
        )
        .expect("append final assistant");
        db.append_transcript_item(
            &ref_thread.id,
            &TranscriptItem::assistant(
                "a-ref-streaming",
                "未提交的流式半截文本不应被 result 视图返回",
                "刚刚",
                true,
            ),
            now + 2,
        )
        .expect("append streaming assistant");
        ref_thread.id
    };

    let dynamic_tools_seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let replies_by_id = Arc::new(Mutex::new(HashMap::<String, serde_json::Value>::new()));
    let (all_replied_tx, all_replied_rx) = flume::bounded::<()>(1);
    let (both_turns_tx, both_turns_rx) = flume::bounded::<()>(1);
    let (trigger_calls_tx, trigger_calls_rx) = flume::bounded::<(String, String)>(1);

    let tools_srv = Arc::clone(&dynamic_tools_seen);
    let replies_srv = Arc::clone(&replies_by_id);
    let ref_tid_srv = seeded_ref_thread_id.clone();

    let factory: CodexClientFactory = Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let tools = Arc::clone(&tools_srv);
        let replies = Arc::clone(&replies_srv);
        let all_tx = all_replied_tx.clone();
        let both_tx = both_turns_tx.clone();
        let trigger_rx = trigger_calls_rx.clone();
        let ref_tid = ref_tid_srv.clone();

        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let mut thread_seq = 0usize;
            let mut turns_started = 0usize;
            let mut a_delegation_id: Option<String> = None;

            let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };

            loop {
                line.clear();
                if br.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let msg: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                match msg.get("method").and_then(|v| v.as_str()) {
                    Some("initialize") => {
                        assert_eq!(
                            msg["params"]["capabilities"]["experimentalApi"],
                            serde_json::json!(true),
                            "initialize must enable experimentalApi=true"
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": msg["id"],
                                "result": {
                                    "userAgent": "mock-codex/0.167.0",
                                    "codexHome": "C:\\mock",
                                    "platformFamily": "windows",
                                    "platformOs": "windows"
                                }
                            }),
                        );
                    }
                    Some("initialized") => {}
                    Some("thread/start") => {
                        thread_seq += 1;
                        if let Some(arr) = msg["params"]["dynamicTools"].as_array() {
                            let mut guard = tools.lock().unwrap();
                            if guard.is_empty() {
                                for item in arr {
                                    if let Some(name) = item["name"].as_str() {
                                        guard.push(name.to_string());
                                    }
                                }
                            }
                        }
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": msg["id"],
                                "result": {
                                    "thread": { "id": format!("native-dual-{thread_seq}") },
                                    "model": "gpt-6"
                                }
                            }),
                        );
                    }
                    Some("turn/start") => {
                        turns_started += 1;
                        let ntid = msg["params"]["threadId"].as_str().unwrap().to_string();
                        let turn_id = if ntid == "native-dual-1" {
                            "turn-dual-a"
                        } else {
                            "turn-dual-b"
                        };
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": msg["id"],
                                "result": {
                                    "turn": { "id": turn_id, "status": "inProgress", "items": [] }
                                }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/started",
                                "params": {
                                    "threadId": ntid,
                                    "turn": { "id": turn_id, "status": "inProgress", "items": [] }
                                }
                            }),
                        );
                        if turns_started == 2 {
                            let _ = both_tx.try_send(());
                            if let Ok((tid_a, tid_b)) =
                                trigger_rx.recv_timeout(Duration::from_secs(5))
                            {
                                // Fire concurrent item/tool/call requests across BOTH threads.
                                // Thread A attempts to spoof Thread B's caller identity in `arguments`.
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": "dual-call-a-start",
                                        "method": "item/tool/call",
                                        "params": {
                                            "threadId": "native-dual-1",
                                            "turnId": "turn-dual-a",
                                            "callId": "call-a-1",
                                            "tool": "delegate_start",
                                            "arguments": {
                                                "request_id": "shared-req-01",
                                                "prompt": "thread A task",
                                                "harness": "codex",
                                                "caller_thread_id": tid_b,
                                                "caller_principal": format!("codex:{tid_b}"),
                                                "parent_thread_id": tid_b
                                            }
                                        }
                                    }),
                                );
                                // Thread B uses the EXACT SAME `request_id` with a different payload:
                                // must isolate cleanly under Thread B's caller_principal (zero collision!).
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": "dual-call-b-start",
                                        "method": "item/tool/call",
                                        "params": {
                                            "threadId": "native-dual-2",
                                            "turnId": "turn-dual-b",
                                            "callId": "call-b-1",
                                            "tool": "delegate_start",
                                            "arguments": {
                                                "request_id": "shared-req-01",
                                                "prompt": "thread B completely different task",
                                                "harness": "pi",
                                                "caller_thread_id": tid_a
                                            }
                                        }
                                    }),
                                );
                                // Thread B reads the seeded reference thread's finalized result.
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": "dual-call-b-read",
                                        "method": "item/tool/call",
                                        "params": {
                                            "threadId": "native-dual-2",
                                            "turnId": "turn-dual-b",
                                            "callId": "call-b-2",
                                            "tool": "thread_read",
                                            "arguments": {
                                                "thread_id": ref_tid,
                                                "view": "result"
                                            }
                                        }
                                    }),
                                );
                            }
                        }
                    }
                    None if msg.get("id").is_some() => {
                        let key = msg["id"].as_str().unwrap_or("").to_string();
                        if key == "dual-call-a-start"
                            && let Some(txt) =
                                msg["result"]["contentItems"][0]["text"].as_str()
                            && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(txt)
                            && let Some(del_id) = parsed["delegation"]["id"].as_str()
                        {
                            a_delegation_id = Some(del_id.to_string());
                            // Thread B tries to snoop Thread A's delegation_id -> must get 403!
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": "dual-call-b-snoop",
                                    "method": "item/tool/call",
                                    "params": {
                                        "threadId": "native-dual-2",
                                        "turnId": "turn-dual-b",
                                        "callId": "call-b-3",
                                        "tool": "delegate_status",
                                        "arguments": { "delegation_id": del_id }
                                    }
                                }),
                            );
                        }
                        let mut map = replies.lock().unwrap();
                        map.insert(key, msg);
                        if map.len() >= 4 && a_delegation_id.is_some() {
                            let _ = all_tx.try_send(());
                        }
                    }
                    _ => {}
                }
            }
        });
        Ok(CodexClient::from_io(s2c_read, c2s_write, None))
    });

    let handle = CoreRuntime::spawn_file_with_codex_factory(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        factory,
    );
    let mut guard = EventSeqGuard::new();
    handle
        .try_send(UiCommand::OpenWorkspace {
            path: r"D:\m4-03-dual".into(),
        })
        .unwrap();
    let ws_id = loop {
        if let CoreEvent::WorkspaceOpened { project, .. } = wait_event(&handle, &mut guard).event
        {
            break project.id;
        }
    };

    // Start Thread A and Thread B concurrently on the single shared Codex process.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "run thread A".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let tid_a = loop {
        if let CoreEvent::PromptSubmitted { thread, .. } = wait_event(&handle, &mut guard).event
        {
            break thread.id;
        }
    };

    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: None,
            content: "run thread B".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let tid_b = loop {
        if let CoreEvent::PromptSubmitted { thread, .. } = wait_event(&handle, &mut guard).event
        {
            break thread.id;
        }
    };
    assert_ne!(tid_a, tid_b);

    both_turns_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("both concurrent turns started");
    // Wait until both threads record their actual `native_session_id` mapping and reach Running.
    let mut running_seen = HashSet::new();
    let mut native_to_local = HashMap::<String, String>::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    while (running_seen.len() < 2 || native_to_local.len() < 2) && Instant::now() < deadline {
        if let Some(ev) = handle.recv_event_timeout(Duration::from_millis(100)) {
            assert!(guard.accept_seq(ev.seq));
            match ev.event {
                CoreEvent::NativeSessionUpdated {
                    thread_id,
                    native_session_id: Some(native_id),
                } => {
                    native_to_local.insert(native_id, thread_id);
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id,
                    state: ThreadRunState::Running { .. },
                    ..
                } => {
                    running_seen.insert(thread_id);
                }
                _ => {}
            }
        }
    }
    assert_eq!(running_seen.len(), 2, "both threads must reach Running");
    let owner_of_native_1 = native_to_local
        .get("native-dual-1")
        .cloned()
        .expect("native-dual-1 mapped");
    let owner_of_native_2 = native_to_local
        .get("native-dual-2")
        .cloned()
        .expect("native-dual-2 mapped");
    assert_ne!(owner_of_native_1, owner_of_native_2);

    trigger_calls_tx
        .send((owner_of_native_1.clone(), owner_of_native_2.clone()))
        .expect("trigger concurrent tool calls");
    all_replied_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("all 4 dynamic tool calls must complete without deadlock");

    assert_eq!(
        *dynamic_tools_seen.lock().unwrap(),
        vec![
            "delegate_start",
            "delegate_status",
            "thread_read",
            "thread_watch",
            "thread_watches"
        ]
    );

    let replies = replies_by_id.lock().unwrap();
    let parse_body = |id: &str| -> (bool, serde_json::Value) {
        let reply = replies.get(id).expect("missing reply");
        let success = reply["result"]["success"].as_bool().unwrap();
        let text = reply["result"]["contentItems"][0]["text"].as_str().unwrap();
        (success, serde_json::from_str(text).unwrap())
    };

    // 1. native-dual-1's spoofed caller_thread_id=owner_of_native_2 MUST be ignored; bound strictly to owner_of_native_1!
    let (ok_a, body_a) = parse_body("dual-call-a-start");
    assert!(ok_a, "thread A delegate_start must succeed: {body_a}");
    assert_eq!(
        body_a["caller_thread_id"],
        serde_json::json!(owner_of_native_1)
    );
    assert_eq!(
        body_a["caller_principal"],
        serde_json::json!(format!("codex:{owner_of_native_1}"))
    );
    assert_eq!(
        body_a["delegation"]["parent_thread_id"],
        serde_json::json!(owner_of_native_1)
    );
    assert_eq!(
        body_a["delegation"]["caller_principal"],
        serde_json::json!(format!("codex:{owner_of_native_1}"))
    );

    // 2. native-dual-2's identical request_id isolates cleanly under owner_of_native_2 with zero cross-talk!
    let (ok_b, body_b) = parse_body("dual-call-b-start");
    assert!(ok_b, "thread B delegate_start must succeed: {body_b}");
    assert_eq!(
        body_b["caller_thread_id"],
        serde_json::json!(owner_of_native_2)
    );
    assert_eq!(
        body_b["delegation"]["caller_principal"],
        serde_json::json!(format!("codex:{owner_of_native_2}"))
    );
    assert_ne!(body_a["delegation"]["id"], body_b["delegation"]["id"]);

    // 3. Thread B's `thread_read` returns the finalized assistant result, excluding streaming draft.
    let (ok_read, body_read) = parse_body("dual-call-b-read");
    assert!(ok_read, "thread_read must succeed: {body_read}");
    assert_eq!(body_read["thread_id"], serde_json::json!(seeded_ref_thread_id));
    assert_eq!(
        body_read["result"]["content"],
        serde_json::json!("构建全绿，137 项单测通过。")
    );

    // 4. Thread B snooping Thread A's delegation_id is rejected with 403.
    let (ok_snoop, body_snoop) = parse_body("dual-call-b-snoop");
    assert!(!ok_snoop, "cross-thread delegation snoop must fail");
    assert_eq!(body_snoop["status_code"], serde_json::json!(403));

    // Verify persisted SQLite state via dedicated oneshot ControlClient:
    // Thread A's Codex delegation auto-dispatched a child thread (Dispatching/Accepted),
    // while Thread B's Pi delegation (pi_factory disabled here) remains Registered.
    let listed = handle
        .control()
        .list_delegations(DelegationListFilter::default())
        .expect("list delegations");
    assert_eq!(listed.len(), 2);
    let del_a = listed
        .iter()
        .find(|d| d.harness == HarnessKind::Codex)
        .expect("codex delegation");
    assert!(
        matches!(
            del_a.phase,
            DelegationPhase::Dispatching | DelegationPhase::Accepted
        ),
        "codex delegation should auto-dispatch child thread, got {:?}",
        del_a.phase
    );
    assert!(
        del_a.child_thread_id.is_some(),
        "codex delegation must bind spawned child_thread_id"
    );
    let del_b = listed
        .iter()
        .find(|d| d.harness == HarnessKind::Pi)
        .expect("pi delegation");
    assert_eq!(del_b.phase, DelegationPhase::Registered);

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn m4_03_stale_generation_cancelled_turn_and_r018_resend_race_guards() {
    use std::io::{BufRead, BufReader, Read, Write};

    use crate::delegation::DelegationListFilter;

    let (turn1_inflight_tx, turn1_inflight_rx) = flume::bounded::<()>(1);
    let (turn2_inflight_tx, turn2_inflight_rx) = flume::bounded::<()>(1);
    let (release_race_tx, release_race_rx) = flume::bounded::<()>(1);
    let (tool_replies_done_tx, tool_replies_done_rx) = flume::bounded::<()>(1);
    let replies_by_id = Arc::new(Mutex::new(HashMap::<String, serde_json::Value>::new()));
    let replies_srv = Arc::clone(&replies_by_id);

    let factory: CodexClientFactory = Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let t1_tx = turn1_inflight_tx.clone();
        let t2_tx = turn2_inflight_tx.clone();
        let rel_rx = release_race_rx.clone();
        let done_tx = tool_replies_done_tx.clone();
        let replies = Arc::clone(&replies_srv);

        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let mut turn_count = 0usize;
            let mut turn1_rpc_id: Option<serde_json::Value> = None;

            let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };

            loop {
                line.clear();
                if br.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let msg: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                match msg.get("method").and_then(|v| v.as_str()) {
                    Some("initialize") => send(
                        &mut w,
                        serde_json::json!({
                            "id": msg["id"],
                            "result": {
                                "userAgent": "mock-codex/0.167.0",
                                "codexHome": "C:\\mock",
                                "platformFamily": "windows",
                                "platformOs": "windows"
                            }
                        }),
                    ),
                    Some("initialized") => {}
                    Some("thread/start") => send(
                        &mut w,
                        serde_json::json!({
                            "id": msg["id"],
                            "result": {
                                "thread": { "id": "native-race-1" },
                                "model": "gpt-6"
                            }
                        }),
                    ),
                    Some("turn/start") => {
                        turn_count += 1;
                        if turn_count == 1 {
                            // Hold turn 1 RPC reply so StopTurn + immediate resend happens mid-flight!
                            turn1_rpc_id = Some(msg["id"].clone());
                            let _ = t1_tx.try_send(());
                        } else {
                            let turn2_rpc_id = msg["id"].clone();
                            let _ = t2_tx.try_send(());
                            let _ = rel_rx.recv_timeout(Duration::from_secs(5));

                            // R-018 narrow race: emit late `turn/started` AND late `item/tool/call`
                            // for the cancelled old turn BEFORE releasing turn 1 & turn 2 RPC replies!
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/started",
                                    "params": {
                                        "threadId": "native-race-1",
                                        "turn": { "id": "turn-cancelled-1", "status": "inProgress", "items": [] }
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": "stale-tool-before-confirm",
                                    "method": "item/tool/call",
                                    "params": {
                                        "threadId": "native-race-1",
                                        "turnId": "turn-cancelled-1",
                                        "callId": "call-old-1",
                                        "tool": "delegate_start",
                                        "arguments": { "request_id": "should-never-exist-1", "prompt": "stale" }
                                    }
                                }),
                            );

                            // Now reply to old turn 1 (cancelled) and new turn 2 (live).
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": turn1_rpc_id.take().unwrap(),
                                    "result": {
                                        "turn": { "id": "turn-cancelled-1", "status": "inProgress", "items": [] }
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": turn2_rpc_id,
                                    "result": {
                                        "turn": { "id": "turn-live-2", "status": "inProgress", "items": [] }
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/started",
                                    "params": {
                                        "threadId": "native-race-1",
                                        "turn": { "id": "turn-live-2", "status": "inProgress", "items": [] }
                                    }
                                }),
                            );
                            // Also emit late `turn/completed` for cancelled turn 1 -> must NOT kill turn-live-2!
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/completed",
                                    "params": {
                                        "threadId": "native-race-1",
                                        "turn": { "id": "turn-cancelled-1", "status": "interrupted", "items": [], "durationMs": 5 }
                                    }
                                }),
                            );
                            // Emit a second late tool call from cancelled turn 1 AND a legitimate tool call from live turn 2.
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": "stale-tool-after-confirm",
                                    "method": "item/tool/call",
                                    "params": {
                                        "threadId": "native-race-1",
                                        "turnId": "turn-cancelled-1",
                                        "callId": "call-old-2",
                                        "tool": "delegate_start",
                                        "arguments": { "request_id": "should-never-exist-2", "prompt": "stale 2" }
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": "live-tool-turn-2",
                                    "method": "item/tool/call",
                                    "params": {
                                        "threadId": "native-race-1",
                                        "turnId": "turn-live-2",
                                        "callId": "call-live-2",
                                        "tool": "delegate_start",
                                        "arguments": { "request_id": "valid-turn-2", "prompt": "live task", "harness": "pi" }
                                    }
                                }),
                            );
                        }
                    }
                    Some("turn/interrupt") => {
                        send(&mut w, serde_json::json!({ "id": msg["id"], "result": {} }));
                    }
                    None if msg.get("id").is_some() => {
                        let key = msg["id"].as_str().unwrap_or("").to_string();
                        let mut map = replies.lock().unwrap();
                        map.insert(key, msg);
                        if map.len() >= 3 {
                            let _ = done_tx.try_send(());
                        }
                    }
                    _ => {}
                }
            }
        });
        Ok(CodexClient::from_io(s2c_read, c2s_write, None))
    });

    let handle = CoreRuntime::spawn_in_memory_with_factories(
        CoreRuntimeConfig::default(),
        Some(factory),
        None,
    );
    let mut guard = EventSeqGuard::new();
    handle
        .try_send(UiCommand::OpenWorkspace {
            path: r"D:\m4-03-race".into(),
        })
        .unwrap();
    let ws_id = loop {
        if let CoreEvent::WorkspaceOpened { project, .. } = wait_event(&handle, &mut guard).event
        {
            break project.id;
        }
    };

    // 1. Submit Turn 1 and wait until `turn/start` is in flight (unconfirmed).
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "turn 1 to be stopped mid-flight".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let thread_id = loop {
        if let CoreEvent::PromptSubmitted { thread, .. } = wait_event(&handle, &mut guard).event
        {
            break thread.id;
        }
    };
    turn1_inflight_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("turn 1 in flight");

    // 2. StopTurn while turn 1 is still unconfirmed, then immediately resend Turn 2!
    handle
        .try_send(UiCommand::StopTurn {
            thread_id: thread_id.clone(),
        })
        .unwrap();
    loop {
        if matches!(wait_event(&handle, &mut guard).event, CoreEvent::TurnStopped { .. }) {
            break;
        }
    }
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(thread_id),
            content: "turn 2 immediate resend".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    turn2_inflight_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("turn 2 in flight");

    // 3. Release the R-018 race sequence and verify all 3 tool call outcomes.
    release_race_tx.send(()).unwrap();
    tool_replies_done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("all 3 tool calls answered");

    let replies = replies_by_id.lock().unwrap();
    let stale1 = &replies["stale-tool-before-confirm"];
    let stale2 = &replies["stale-tool-after-confirm"];
    let live2 = &replies["live-tool-turn-2"];

    assert_eq!(stale1["result"]["success"], serde_json::json!(false));
    assert!(
        stale1["result"]["contentItems"][0]["text"]
            .as_str()
            .unwrap()
            .contains("stale_turn_binding"),
        "late pre-confirm tool call from cancelled turn must be rejected"
    );
    assert_eq!(stale2["result"]["success"], serde_json::json!(false));
    assert!(
        stale2["result"]["contentItems"][0]["text"]
            .as_str()
            .unwrap()
            .contains("stale_turn_binding"),
        "late post-confirm tool call from cancelled turn must be rejected"
    );
    assert_eq!(
        live2["result"]["success"],
        serde_json::json!(true),
        "legitimate tool call on turn-live-2 must succeed"
    );

    // SQLite must contain ONLY the legitimate `valid-turn-2` delegation (zero stale side effects).
    let delegations = handle
        .control()
        .list_delegations(DelegationListFilter::default())
        .expect("list delegations");
    assert_eq!(delegations.len(), 1);
    assert_eq!(delegations[0].request_id, "valid-turn-2");

    handle.shutdown();

    // Direct unit check for stale `connection_generation` rejection in `CoreWorker::handle_codex_dynamic_tool_call`.
    let (c2s_r, c2s_w) = std::io::pipe().unwrap();
    let (_s2c_r, s2c_w) = std::io::pipe().unwrap();
    let client_live = CodexClient::from_io(_s2c_r, c2s_w, None);
    let live_gen = client_live.connection_generation();
    let stale_gen = live_gen.saturating_sub(1);
    assert_ne!(stale_gen, live_gen);

    let mut db = WorkbenchDb::open_in_memory().unwrap();
    let now = unix_epoch_ms();
    let ws = db.open_or_create_project(r"D:\stale-gen", now).unwrap();
    let thr = db
        .create_thread(&ws.id, "gen-test", HarnessKind::Codex, None, None, None, now)
        .unwrap();
    db.update_thread_native_session(&thr.id, Some("native-gen-1"), now)
        .unwrap();

    let (async_tx, async_rx) = flume::bounded(8);
    let mut worker = CoreWorker {
        db,
        seq_gen: SeqGenerator::new(),
        subscriptions: EventSubscriptionRegistry::new(),
        shared: Arc::new(SharedChannelState::default()),
        async_result_tx: async_tx,
        async_result_rx: Some(async_rx),
        pending_turn_launches: PendingTurnLaunchGuard::new(),
        codex_dispatch_workers: Vec::new(),
        codex_factory: None,
        codex_client: Some(client_live),
        codex_catalog: Vec::new(),
        pi_factory: None,
        agy_factory: None,
        agy_native_home: None,
        codex_mode: CoreCodexMode::Disabled,
        pi_mode: CorePiMode::Disabled,
        agy_quota_mode: CoreAgyMode::Disabled,
        btw_tasks: HashMap::new(),
        btw_finished_workers: Vec::new(),
        agy_quota: None,
        agy_quota_in_flight: false,
        agy_quota_worker: None,
        agy_quota_done_rx: None,
        agy_quota_last_fetched_at: None,
        agy_quota_failure_count: 0,
        price_catalog: Arc::new(ModelPriceCatalog::builtin()),
        agy_usage_generations: HashMap::new(),
        agy_usage_in_flight: HashSet::new(),
        agy_usage_queued: HashMap::new(),
        codex_last_billed_totals: HashMap::new(),
        agy_native_reader: Arc::new(FsAgyNativeStateReader::new(None)),
        agy_idle_reclaim_timeout: None,
        agy_wake_poll_interval: DEFAULT_AGY_WAKE_POLL_INTERVAL,
        agy_wake_expect_timeout: DEFAULT_AGY_WAKE_EXPECT_TIMEOUT,
        agy_clients: HashMap::new(),
        agy_session_ids: HashMap::new(),
        agy_config_options: HashMap::new(),
        agy_available_models: HashMap::new(),
        agy_prompt_image_support: HashMap::new(),
        agy_current_modes: HashMap::new(),
        agy_pending_mode_restore: HashMap::new(),
        active_agy_turns: HashMap::new(),
        agy_inflight_tools_by_wire_id: HashMap::new(),
        agy_aborted_prompt_ids: HashMap::new(),
        pending_agy_interactions: HashMap::new(),
        agy_lifecycles: HashMap::new(),
        agy_last_activity_at: HashMap::new(),
        agy_auto_reclaim_blocked_kinds: HashMap::new(),
        agy_reclaim_done_rxs: HashMap::new(),
        agy_reclaim_workers: HashMap::new(),
        last_agy_resume_latency_ms: None,
        last_agy_resumed_session_id: None,
        agy_background_trackers: HashMap::new(),
        agy_wake_observers: HashMap::new(),
        agy_last_emitted_bg_status: HashMap::new(),
        pi_idle_reclaim_timeout: None,
        pi_clients: HashMap::new(),
        pi_catalog: Vec::new(),
        pi_thinking_levels: Vec::new(),
        active_pi_turns: HashMap::new(),
        next_pi_turn_token: 1,
        pi_aborted_turn_tokens: HashMap::new(),
        pi_compacting_threads: HashSet::new(),
        pi_lifecycles: HashMap::new(),
        pi_last_activity_at: HashMap::new(),
        pi_auto_reclaim_blocked_kinds: HashMap::new(),
        pi_reclaim_done_rxs: HashMap::new(),
        pi_reclaim_workers: HashMap::new(),
        last_pi_resume_latency_ms: None,
        last_pi_resumed_session_id: None,
        pending_pi_interactions: HashMap::new(),
        codex_lifecycle: ProcessLifecycleQueue::new(),
        codex_hosted_threads: HashSet::new(),
        compacting_threads: HashSet::new(),
        interrupting_turns: HashMap::new(),
        active_background_tasks: HashMap::new(),
        reclaim_done_rx: None,
        reclaim_worker: None,
        last_resume_latency_ms: None,
        last_resumed_session_id: None,
        native_to_local_thread: HashMap::from([("native-gen-1".into(), thr.id.clone())]),
        attached_native_threads: HashSet::new(),
        active_turns: HashMap::from([(
            thr.id.clone(),
            ActiveCodexTurn {
                connection_generation: live_gen,
                launch_id: 1,
                native_thread_id: "native-gen-1".into(),
                turn_id: "turn-1".into(),
                prompt_text: "hi".into(),
                images: Vec::new(),
                image_sha256s: Vec::new(),
                model_id: None,
                thinking_level: None,
                started_at: Instant::now(),
                first_output_at: None,
                last_elapsed_secs: 0,
                last_action_summary: String::new(),
                turn_metrics: TurnMetrics::empty(),
                in_flight_text: HashMap::new(),
                in_flight_reasoning: HashMap::new(),
                in_flight_tool_output: HashMap::new(),
                pending_file_previews: HashMap::new(),
                confirmed_file_changes: Vec::new(),
            },
        )]),
        cancelled_codex_turns: HashMap::new(),
        codex_cancelled_unconfirmed_launches: HashMap::new(),
        pending_server_requests: HashMap::new(),
        pending_disconnect_checks: HashMap::new(),
        pending_disconnect_retries: HashMap::new(),
        last_completed_turn_ids: HashMap::new(),
        memory_sampler: ProcessTreeSampler::new(),
        last_memory_sample_at: Instant::now(),
        notice_seq: 0,
        control_pipe_name: None,
        session_credentials: SessionCredentialRegistry::new(),
        active_delegations_by_child: HashMap::new(),
        in_flight_watch_wakes: HashMap::new(),
        watchdog: Watchdog::from_runtime(&CoreRuntimeConfig::default()),
        child_turn_last_activity_at: HashMap::new(),
        host_identity: HostIdentity::generate_ephemeral().unwrap(),
        pairing_nonces: PairingNonceRegistry::new(),
        peer_trust_store: LivePeerTrustStore::new(),
        peer_shared: Arc::new(PeerRuntimeShared::new()),
        peer_net: Arc::new(PeerNetworkRuntime::new()),
        peer_control_client: ControlClient::new(flume::bounded(1).0),
        remote_views: RemoteHostViewManager::new(),
        active_remote_stream: None,
        remote_stream_gen: 0,
        remote_watch_subscribers: HashMap::new(),
        peer_relay_url: None,
        peer_relay_tls: RelayTlsConfig::SystemRoots,
        peer_disable_direct_for_test: false,
        next_local_import_batch_id: 0,
        active_local_imports: HashMap::new(),
        local_session_cancel: Arc::new(AtomicBool::new(false)),
        local_session_workers: Vec::new(),
        bili_config: BiliConfig::default(),
        bili_manager: BiliManager::new(),
        bili_injector: BiliLaunchInjector::default(),
        bili_service_status: BiliServiceStatus::Stopped,
        bili_discovered_binary: None,
        bili_pi_plugin: BiliPiPluginStatus::default(),
        bili_codex_ca_path: None,
        bili_codex_ca_missing_reason: None,
        bili_harness_needs_restart: BTreeMap::new(),
        bili_last_checked_at: None,
        bili_last_error: None,
        bili_probe_generation: 0,
        bili_session_in_flight: HashSet::new(),
        bili_cancel: Arc::new(AtomicBool::new(false)),
        bili_workers: Vec::new(),
        codex_bili_fingerprint: None,
        pi_bili_fingerprints: HashMap::new(),
        agy_bili_fingerprints: HashMap::new(),
    };

    worker.handle_codex_event(CodexEvent::DynamicToolCallRequested(Box::new(
        CodexDynamicToolCallRequest {
            connection_generation: stale_gen,
            request_id: serde_json::json!("old-gen-call"),
            request_key: "s:old-gen-call".into(),
            thread_id: "native-gen-1".into(),
            turn_id: "turn-1".into(),
            call_id: "call-old-gen".into(),
            namespace: None,
            tool: "delegate_start".into(),
            arguments: serde_json::json!({
                "request_id": "stale-gen-should-drop",
                "prompt": "must not persist"
            }),
        },
    )));

    let persisted = list_delegations(&worker.db, &DelegationListFilter::default()).unwrap();
    assert!(
        persisted.is_empty(),
        "stale connection_generation tool call must be dropped with zero DB side effects"
    );

    drop(s2c_w);
    worker.shutdown_codex();
    let mut written = String::new();
    let mut br = BufReader::new(c2s_r);
    let _ = br.read_to_string(&mut written);
    assert!(
        written.is_empty(),
        "stale connection_generation callback must not write anything to live connection pipe: {written}"
    );
}

#[test]
fn m4_03_codex_cold_resume_preserves_dynamic_tools_without_resending_specs() {
    use std::io::{BufRead, BufReader, Write};

    let spawn_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let resume_had_dynamic_tools = Arc::new(Mutex::new(false));
    let post_resume_reply = Arc::new(Mutex::new(None::<serde_json::Value>));
    let (done_tx, done_rx) = flume::bounded::<()>(1);

    let spawn_f = Arc::clone(&spawn_count);
    let resume_tools_f = Arc::clone(&resume_had_dynamic_tools);
    let reply_f = Arc::clone(&post_resume_reply);

    let factory: CodexClientFactory = Arc::new(move || {
        let instance = spawn_f.fetch_add(1, Ordering::SeqCst) + 1;
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let resume_tools = Arc::clone(&resume_tools_f);
        let reply_slot = Arc::clone(&reply_f);
        let done = done_tx.clone();

        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };

            loop {
                line.clear();
                if br.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let msg: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                match msg.get("method").and_then(|v| v.as_str()) {
                    Some("initialize") => send(
                        &mut w,
                        serde_json::json!({
                            "id": msg["id"],
                            "result": {
                                "userAgent": "mock-codex/0.167.0",
                                "codexHome": "C:\\mock",
                                "platformFamily": "windows",
                                "platformOs": "windows"
                            }
                        }),
                    ),
                    Some("initialized") => {}
                    Some("thread/start") => {
                        assert_eq!(instance, 1, "only instance 1 should call thread/start");
                        assert!(
                            msg["params"]["dynamicTools"]
                                .as_array()
                                .is_some_and(|a| a.len() == default_workbench_dynamic_tools().len()),
                            "initial thread/start must register default dynamicTools"
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": msg["id"],
                                "result": { "thread": { "id": "native-cold-1" }, "model": "gpt-6" }
                            }),
                        );
                    }
                    Some("thread/resume") => {
                        assert_eq!(instance, 2, "instance 2 must cold-resume existing native session");
                        *resume_tools.lock().unwrap() =
                            msg["params"].get("dynamicTools").is_some();
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": msg["id"],
                                "result": { "thread": { "id": "native-cold-1" }, "model": "gpt-6" }
                            }),
                        );
                    }
                    Some("turn/start") => {
                        let turn_id = format!("turn-inst-{instance}");
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": msg["id"],
                                "result": { "turn": { "id": turn_id, "status": "inProgress", "items": [] } }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/started",
                                "params": {
                                    "threadId": "native-cold-1",
                                    "turn": { "id": turn_id, "status": "inProgress", "items": [] }
                                }
                            }),
                        );
                        if instance == 1 {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": "call-inst-1",
                                    "method": "item/tool/call",
                                    "params": {
                                        "threadId": "native-cold-1",
                                        "turnId": "turn-inst-1",
                                        "callId": "c-inst-1",
                                        "tool": "delegate_start",
                                        "arguments": {
                                            "request_id": "cold-survive-01",
                                            "prompt": "persisted before restart",
                                            "harness": "pi"
                                        }
                                    }
                                }),
                            );
                        } else {
                            // After cold resume, model invokes `delegate_status` to read back the delegation!
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": "call-inst-2",
                                    "method": "item/tool/call",
                                    "params": {
                                        "threadId": "native-cold-1",
                                        "turnId": "turn-inst-2",
                                        "callId": "c-inst-2",
                                        "tool": "delegate_status",
                                        "arguments": { "request_id": "cold-survive-01" }
                                    }
                                }),
                            );
                        }
                    }
                    None if msg.get("id") == Some(&serde_json::json!("call-inst-1")) => {
                        assert_eq!(msg["result"]["success"], serde_json::json!(true));
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": "native-cold-1",
                                    "turn": { "id": "turn-inst-1", "status": "completed", "items": [], "durationMs": 20 }
                                }
                            }),
                        );
                    }
                    None if msg.get("id") == Some(&serde_json::json!("call-inst-2")) => {
                        *reply_slot.lock().unwrap() = Some(msg);
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": "native-cold-1",
                                    "turn": { "id": "turn-inst-2", "status": "completed", "items": [], "durationMs": 20 }
                                }
                            }),
                        );
                        let _ = done.try_send(());
                    }
                    _ => {}
                }
            }
        });
        Ok(CodexClient::from_io(s2c_read, c2s_write, None))
    });

    let handle = CoreRuntime::spawn_in_memory_with_factories(
        CoreRuntimeConfig::default(),
        Some(factory),
        None,
    );
    let mut guard = EventSeqGuard::new();
    handle
        .try_send(UiCommand::OpenWorkspace {
            path: r"D:\m4-03-cold".into(),
        })
        .unwrap();
    let ws_id = loop {
        if let CoreEvent::WorkspaceOpened { project, .. } = wait_event(&handle, &mut guard).event
        {
            break project.id;
        }
    };

    // Turn 1 on Codex process generation 1: registers tools and runs `delegate_start`.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "turn 1".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut local_tid = String::new();
    loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => local_tid = thread.id,
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } => break,
            _ => {}
        }
    }

    // Reclaim idle Codex process (simulates full process restart).
    handle
        .try_send(UiCommand::ReclaimIdleProcess {
            harness: HarnessKind::Codex,
        })
        .unwrap();
    loop {
        if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
            && report.phase == ReclaimPhase::Reclaimed
        {
            break;
        }
    }

    // Turn 2 on Codex process generation 2: cold-resumes without re-sending dynamicTools,
    // and still handles `item/tool/call` (`delegate_status`) cleanly.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(local_tid),
            content: "turn 2 after cold resume".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("post-resume dynamic tool call must complete");

    assert_eq!(spawn_count.load(Ordering::SeqCst), 2);
    assert!(
        !*resume_had_dynamic_tools.lock().unwrap(),
        "thread/resume must not re-send dynamicTools"
    );
    let reply = post_resume_reply
        .lock()
        .unwrap()
        .clone()
        .expect("post-resume reply captured");
    assert_eq!(reply["result"]["success"], serde_json::json!(true));
    let body: serde_json::Value =
        serde_json::from_str(reply["result"]["contentItems"][0]["text"].as_str().unwrap())
            .unwrap();
    assert_eq!(
        body["delegation"]["request_id"],
        serde_json::json!("cold-survive-01")
    );

    handle.shutdown();
}

#[test]
fn m4_06_core_runtime_versioned_drafts_and_non_user_submit_origins_end_to_end() {
    let handle = CoreRuntime::spawn_in_memory(CoreRuntimeConfig::default());
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: r"D:\Projects\m4-06-runtime".into(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    handle
        .try_send(UiCommand::CreateThread {
            workspace_id: ws_id.clone(),
            title: "主会话".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    let parent_tid = match wait_event(&handle, &mut guard).event {
        CoreEvent::ThreadCreated { thread, .. } => thread.id,
        other => panic!("expected ThreadCreated, got {other:?}"),
    };

    let ref_chip = ThreadReference::local(&parent_tid, "主会话", HarnessKind::Codex);

    // Save v2 draft with reference chip, then verify stale v1 SaveDraft is rejected (`applied: false`).
    let v2_payload = DraftPayload {
        draft_key: parent_tid.clone(),
        text: "用户草稿 v2".into(),
        references: vec![ref_chip.clone()],
        annotations: Vec::new(),
        images: Vec::new(),
        files: Vec::new(),
        version: 2,
    };
    handle
        .try_send(UiCommand::SaveDraft {
            payload: v2_payload.clone(),
        })
        .unwrap();
    match wait_event(&handle, &mut guard).event {
        CoreEvent::DraftSaved {
            draft_key,
            version,
            applied,
            ..
        } => {
            assert_eq!(draft_key, parent_tid);
            assert_eq!(version, 2);
            assert!(applied);
        }
        other => panic!("expected DraftSaved v2, got {other:?}"),
    }

    handle
        .try_send(UiCommand::SaveDraft {
            payload: DraftPayload {
                draft_key: parent_tid.clone(),
                text: "旧草稿 v1".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                images: Vec::new(),
                files: Vec::new(),
                version: 1,
            },
        })
        .unwrap();
    match wait_event(&handle, &mut guard).event {
        CoreEvent::DraftSaved {
            version, applied, ..
        } => {
            assert_eq!(version, 1);
            assert!(!applied, "stale SaveDraft must not overwrite newer draft");
        }
        other => panic!("expected DraftSaved v1 rejection, got {other:?}"),
    }

    // Background Delegation creates child thread -> carries SubmitOrigin::Delegation,
    // records parent_thread_id, and leaves parent_tid's v2 draft untouched.
    let bg_origin = SubmitOrigin::Delegation {
        request_id: "req-rt-child-1".into(),
        parent_thread_id: parent_tid.clone(),
    };
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "委派子会话执行检查".into(),
            harness: HarnessKind::Pi,
            model_id: None,
            thinking_level: None,
            origin: bg_origin.clone(),
            references: Vec::new(),
        })
        .unwrap();
    match wait_event(&handle, &mut guard).event {
        CoreEvent::PromptSubmitted {
            thread,
            created_new_thread,
            origin,
            ..
        } => {
            assert!(created_new_thread);
            assert_eq!(origin, bg_origin);
            assert_eq!(thread.parent_thread_id.as_deref(), Some(parent_tid.as_str()));
            assert_eq!(
                thread.delegation_request_id.as_deref(),
                Some("req-rt-child-1")
            );
        }
        other => panic!("expected background PromptSubmitted, got {other:?}"),
    }

    // Select parent thread and verify its versioned DraftPayload (text + chips + version=2) survived intact.
    handle
        .try_send(UiCommand::SelectThread {
            thread_id: parent_tid.clone(),
            tail_limit: 20,
        })
        .unwrap();
    match wait_event(&handle, &mut guard).event {
        CoreEvent::ThreadSelected { draft, .. } => {
            assert_eq!(draft, Some(v2_payload));
        }
        other => panic!("expected ThreadSelected, got {other:?}"),
    }

    // WatchWake submission to parent thread also preserves draft.
    let watch_origin = SubmitOrigin::WatchWake {
        watch_ids: vec!["w-1".into()],
    };
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(parent_tid.clone()),
            content: "子任务已完成汇报".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: watch_origin.clone(),
            references: Vec::new(),
        })
        .unwrap();
    match wait_event(&handle, &mut guard).event {
        CoreEvent::PromptSubmitted { origin, .. } => assert_eq!(origin, watch_origin),
        other => panic!("expected WatchWake PromptSubmitted, got {other:?}"),
    }

    handle
        .try_send(UiCommand::SelectThread {
            thread_id: parent_tid,
            tail_limit: 20,
        })
        .unwrap();
    match wait_event(&handle, &mut guard).event {
        CoreEvent::ThreadSelected { draft, .. } => {
            assert_eq!(draft.as_ref().map(|d| d.text.as_str()), Some("用户草稿 v2"));
            assert_eq!(draft.as_ref().map(|d| d.references.len()), Some(1));
            assert_eq!(draft.as_ref().map(|d| d.version), Some(2));
        }
        other => panic!("expected ThreadSelected after WatchWake, got {other:?}"),
    }

    handle.shutdown();
}

#[test]
fn m5_04_background_host_mode_persists_across_restart_and_survives_subscriber_reattach() {
    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-m5-04-bg-persist-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let db_path = dir.join("workbench.db");

    // 1. Fresh DB defaults to background_host_mode = false (DesktopCoupled).
    {
        let handle = Arc::new(CoreRuntime::spawn_file(
            db_path.clone(),
            CoreRuntimeConfig::default(),
        ));
        assert!(handle.is_running());
        #[cfg(any(windows, unix))]
        assert!(handle.is_control_pipe_running());

        let sub1 = handle.subscribe_events(64);
        handle
            .try_send(UiCommand::LoadInitialState {
                thread_page_size: 20,
            })
            .unwrap();
        let ev = sub1
            .recv_timeout(Duration::from_secs(3))
            .expect("InitialStateLoaded");
        match ev {
            crate::control::SubscriberFrame::Event(seq_ev) => match seq_ev.event {
                CoreEvent::InitialStateLoaded(snap) => {
                    assert!(!snap.background_host_mode, "default must be DesktopCoupled");
                }
                other => panic!("expected InitialStateLoaded, got {other:?}"),
            },
            other => panic!("unexpected frame {other:?}"),
        }

        // Enable BackgroundHost mode and verify event + persistence.
        handle
            .try_send(UiCommand::SetBackgroundHostMode { enabled: true })
            .unwrap();
        match sub1
            .recv_timeout(Duration::from_secs(3))
            .expect("BackgroundHostModeChanged")
        {
            crate::control::SubscriberFrame::Event(seq_ev) => {
                assert_eq!(
                    seq_ev.event,
                    CoreEvent::BackgroundHostModeChanged { enabled: true }
                );
            }
            other => panic!("unexpected frame {other:?}"),
        }

        // Simulate closing the GUI window in BackgroundHost mode: drop UI subscriber while
        // shared Arc<CoreHandle> remains alive (CoreRuntime + Named Pipe must stay running).
        drop(sub1);
        assert!(handle.is_running());
        #[cfg(any(windows, unix))]
        assert!(handle.is_control_pipe_running());

        // Simulate reopening the main window from system tray on the exact same Arc<CoreHandle>.
        let sub2 = handle.subscribe_events(64);
        handle
            .try_send(UiCommand::LoadInitialState {
                thread_page_size: 20,
            })
            .unwrap();
        match sub2
            .recv_timeout(Duration::from_secs(3))
            .expect("InitialStateLoaded after reopen")
        {
            crate::control::SubscriberFrame::Event(seq_ev) => match seq_ev.event {
                CoreEvent::InitialStateLoaded(snap) => {
                    assert!(
                        snap.background_host_mode,
                        "reopened window must observe active background_host_mode"
                    );
                }
                other => panic!("expected InitialStateLoaded, got {other:?}"),
            },
            other => panic!("unexpected frame {other:?}"),
        }

        // Explicit shutdown tears down worker & Named Pipe cleanly and idempotently.
        handle.shutdown_sync();
        assert!(!handle.is_running());
        assert!(!handle.is_control_pipe_running());
        handle.shutdown_sync(); // idempotent second call
    }

    // 2. Restart CoreRuntime against the same SQLite DB: background_host_mode = true survives.
    {
        let handle = CoreRuntime::spawn_file(db_path.clone(), CoreRuntimeConfig::default());
        let mut guard = EventSeqGuard::new();
        handle
            .try_send(UiCommand::LoadInitialState {
                thread_page_size: 20,
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::InitialStateLoaded(snap) => {
                assert!(
                    snap.background_host_mode,
                    "background_host_mode=true must persist across restart"
                );
            }
            other => panic!("expected InitialStateLoaded, got {other:?}"),
        }

        // Toggle back to false (DesktopCoupled) and shut down.
        handle
            .try_send(UiCommand::SetBackgroundHostMode { enabled: false })
            .unwrap();
        assert_eq!(
            wait_event(&handle, &mut guard).event,
            CoreEvent::BackgroundHostModeChanged { enabled: false }
        );
        handle.shutdown();
    }

    // 3. Restart again: confirms DesktopCoupled (false) persisted.
    {
        let handle = CoreRuntime::spawn_file(db_path.clone(), CoreRuntimeConfig::default());
        let mut guard = EventSeqGuard::new();
        handle
            .try_send(UiCommand::LoadInitialState {
                thread_page_size: 20,
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::InitialStateLoaded(snap) => {
                assert!(
                    !snap.background_host_mode,
                    "background_host_mode=false must persist across restart"
                );
            }
            other => panic!("expected InitialStateLoaded, got {other:?}"),
        }
        handle.shutdown();
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(windows)]
#[test]
fn m5_04_shutdown_sync_drains_managed_job_object_tree_and_named_pipe_to_zero() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};

    use crate::process::{ManagedProcessTree, ProcessJob, wait_pids_exited};

    let job_slot: Arc<Mutex<Option<Arc<ProcessJob>>>> = Arc::new(Mutex::new(None));
    let job_factory = Arc::clone(&job_slot);

    let factory: CodexClientFactory = Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();

        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/C", "ping -n 30 127.0.0.1 >nul"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let tree = ManagedProcessTree::spawn(&mut cmd).expect("spawn real Windows Job tree");
        let job = tree.job();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if job.alive_pids().map(|p| p.len()).unwrap_or(0) >= 2 {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        *job_factory.lock().unwrap() = Some(job);

        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let msg: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                let method = msg["method"].as_str().unwrap_or("");
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => {
                        send(
                            &mut w,
                            serde_json::json!({ "id": id.unwrap(), "result": {} }),
                        );
                    }
                    "model/list" => {
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "data": [{ "id": "gpt-5.4", "displayName": "GPT-5.4" }] }
                            }),
                        );
                    }
                    _ => {}
                }
                line.clear();
            }
        });

        Ok(CodexClient::from_io_with_process(
            tree, s2c_read, c2s_write, None,
        ))
    });

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-m5-04-shutdown-tree-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let db_path = dir.join("workbench.db");

    let handle = Arc::new(CoreRuntime::spawn_file_with_codex_factory(
        db_path,
        CoreRuntimeConfig::default(),
        factory,
    ));
    let mut guard = EventSeqGuard::new();

    // Trigger Codex spawn via RefreshModels so the real Job Object tree is live.
    handle
        .try_send(UiCommand::RefreshModels {
            harness: HarnessKind::Codex,
        })
        .unwrap();
    loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ModelsLoaded { .. } => break,
            _ => continue,
        }
    }

    let job = job_slot
        .lock()
        .unwrap()
        .clone()
        .expect("managed job must be populated");
    let spawned_pids = job.alive_pids().expect("query alive pids");
    assert!(
        !spawned_pids.is_empty(),
        "managed Job Object child process tree must be alive before shutdown"
    );
    assert!(handle.is_control_pipe_running());
    let pipe_name = handle
        .control_pipe_name()
        .expect("control pipe name")
        .to_string();

    // Execute synchronous full shutdown (equivalent to DesktopCoupled close or tray Quit).
    handle.shutdown_sync();
    assert!(!handle.is_running());
    assert!(!handle.is_control_pipe_running());

    // Zero surviving child processes in OS and Job Object.
    assert!(
        wait_pids_exited(&spawned_pids, Duration::from_secs(3)).is_ok(),
        "all managed Job Object PIDs must exit cleanly after shutdown_sync"
    );
    assert_eq!(job.alive_pids().unwrap_or_default().len(), 0);

    // Named Pipe server is closed (client connect must fail).
    let connect_err = crate::control::pipe::send_raw_pipe_line(
        &pipe_name,
        "{\"ping\":true}",
        Duration::from_millis(200),
    );
    assert!(
        connect_err.is_err(),
        "Named Pipe control server must stop accepting connections after shutdown"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo012_delegate_start_inherits_harness_defaults_and_respects_explicit_overrides() {
    use std::io::{BufRead, BufReader, Write};

    use crate::model::HarnessDefaultConfig;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo012-del-defaults-{}-{}",
        std::process::id(),
        WORKER_UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let db_path = dir.join("workbench.db");

    // 1. Persist per-harness defaults via UiCommand and verify survival across CoreRuntime restart.
    {
        let handle = CoreRuntime::spawn_file(db_path.clone(), CoreRuntimeConfig::default());
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::SetHarnessDefaults {
                harness: HarnessKind::Codex,
                model_id: Some("gpt-5.3-codex".into()),
                thinking_level: Some(ThinkingLevel::Medium),
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::HarnessDefaultsUpdated { defaults } => {
                assert_eq!(
                    defaults.get(&HarnessKind::Codex),
                    Some(&HarnessDefaultConfig {
                        model_id: Some("gpt-5.3-codex".into()),
                        thinking_level: Some(ThinkingLevel::Medium),
                    })
                );
            }
            other => panic!("expected HarnessDefaultsUpdated, got {other:?}"),
        }

        handle
            .try_send(UiCommand::SetHarnessDefaults {
                harness: HarnessKind::Agy,
                model_id: Some("gemini-4-neon".into()),
                thinking_level: Some(ThinkingLevel::High),
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::HarnessDefaultsUpdated { defaults } => {
                assert_eq!(defaults.len(), 2);
            }
            other => panic!("expected HarnessDefaultsUpdated, got {other:?}"),
        }

        handle.shutdown();
    }

    // 2. Restart CoreRuntime with a mock Codex factory that records `(model, effort)` on every `turn/start`.
    let seen_turns: Arc<Mutex<Vec<(Option<String>, Option<String>)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let seen_srv = Arc::clone(&seen_turns);
    let thread_counter = Arc::new(AtomicU64::new(1));
    let thread_counter_srv = Arc::clone(&thread_counter);

    let factory: CodexClientFactory = Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let seen = Arc::clone(&seen_srv);
        let counter = Arc::clone(&thread_counter_srv);

        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let msg: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                let method = msg["method"].as_str().unwrap_or("");
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => {
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": {
                                    "userAgent": "mock-codex/wo012",
                                    "codexHome": "C:\\mock",
                                    "platformFamily": "windows",
                                    "platformOs": "windows"
                                }
                            }),
                        );
                    }
                    "thread/start" => {
                        let seq = counter.fetch_add(1, Ordering::Relaxed);
                        let native_id = format!("native-wo012-{seq}");
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": {
                                    "thread": { "id": native_id },
                                    "model": msg["params"]["model"].as_str().unwrap_or("default"),
                                    "cwd": msg["params"]["cwd"]
                                }
                            }),
                        );
                    }
                    "turn/start" => {
                        let tid = msg["params"]["threadId"].as_str().unwrap().to_string();
                        let model = msg["params"]["model"].as_str().map(str::to_string);
                        let effort = msg["params"]["effort"].as_str().map(str::to_string);
                        seen.lock().unwrap().push((model, effort));
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "turn": { "id": "turn-wo012", "status": "inProgress", "items": [] } }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": tid,
                                    "turn": { "id": "turn-wo012", "status": "completed", "items": [] }
                                }
                            }),
                        );
                    }
                    _ => {}
                }
                line.clear();
            }
        });
        Ok(CodexClient::from_io(s2c_read, c2s_write, None))
    });

    let handle = CoreRuntime::spawn_file_with_codex_factory(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        factory,
    );
    let mut guard = EventSeqGuard::new();

    // Verify `InitialStateLoaded` carries persisted `harness_defaults`.
    handle
        .try_send(UiCommand::LoadInitialState {
            thread_page_size: 20,
        })
        .unwrap();
    let snap = loop {
        if let CoreEvent::InitialStateLoaded(s) = wait_event(&handle, &mut guard).event {
            break s;
        }
    };
    assert_eq!(
        snap.harness_defaults.get(&HarnessKind::Codex),
        Some(&HarnessDefaultConfig {
            model_id: Some("gpt-5.3-codex".into()),
            thinking_level: Some(ThinkingLevel::Medium),
        })
    );

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: r"D:\wo012-del-ws".into(),
        })
        .unwrap();
    let ws_id = loop {
        if let CoreEvent::WorkspaceOpened { project, .. } = wait_event(&handle, &mut guard).event {
            break project.id;
        }
    };

    handle
        .try_send(UiCommand::CreateThread {
            workspace_id: ws_id,
            title: "主调度会话".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    let parent_tid = loop {
        if let CoreEvent::ThreadCreated { thread, .. } = wait_event(&handle, &mut guard).event {
            assert_eq!(thread.model_id.as_deref(), Some("gpt-5.3-codex"));
            assert_eq!(thread.thinking_level, Some(ThinkingLevel::Medium));
            break thread.id;
        }
    };

    let call_delegate = |args: serde_json::Value| -> String {
        let reply = match handle
            .control()
            .call(
                ControlRequest::ExecuteSessionTool {
                    caller_thread_id: parent_tid.clone(),
                    harness: HarnessKind::Codex,
                    caller_principal: format!("codex:{parent_tid}"),
                    command: SessionControlCommand::DelegateStart,
                    arguments: args,
                },
                Duration::from_secs(10),
            )
            .expect("call DelegateStart")
        {
            ControlResponse::SessionToolResult(r) => r,
            other => panic!("expected SessionToolResult, got {other:?}"),
        };
        assert!(reply.ok, "DelegateStart failed: {:?}", reply.body);
        reply.body["delegation"]["child_thread_id"]
            .as_str()
            .expect("child_thread_id")
            .to_string()
    };

    let wait_child_submitted_and_completed =
        |child_tid: &str, guard: &mut EventSeqGuard| -> ThreadSummary {
            let mut submitted: Option<ThreadSummary> = None;
            let mut completed = false;
            while submitted.is_none() || !completed {
                match wait_event(&handle, guard).event {
                    CoreEvent::PromptSubmitted { thread, .. } if thread.id == child_tid => {
                        submitted = Some(thread);
                    }
                    CoreEvent::ThreadStateUpdated {
                        thread_id,
                        state: ThreadRunState::Completed,
                        ..
                    } if thread_id == child_tid => {
                        completed = true;
                    }
                    _ => {}
                }
            }
            submitted.expect("child PromptSubmitted")
        };

    // Case A: DelegateStart omits `model` & `thinking` -> inherits Codex default model & thinking.
    let child_default_tid = call_delegate(serde_json::json!({
        "request_id": "req-wo012-inherit-both",
        "prompt": "inherit codex defaults",
        "harness": "codex"
    }));
    let child_default = wait_child_submitted_and_completed(&child_default_tid, &mut guard);
    assert_eq!(child_default.model_id.as_deref(), Some("gpt-5.3-codex"));
    assert_eq!(child_default.thinking_level, Some(ThinkingLevel::Medium));
    assert_eq!(
        seen_turns.lock().unwrap().last(),
        Some(&(Some("gpt-5.3-codex".into()), Some("medium".into())))
    );

    // Case B: DelegateStart explicitly overrides BOTH `model` & `thinking`.
    let child_override_tid = call_delegate(serde_json::json!({
        "request_id": "req-wo012-override-both",
        "prompt": "explicit model and thinking override",
        "harness": "codex",
        "model": "o3-pro",
        "thinking": "low"
    }));
    let child_override = wait_child_submitted_and_completed(&child_override_tid, &mut guard);
    assert_eq!(child_override.model_id.as_deref(), Some("o3-pro"));
    assert_eq!(child_override.thinking_level, Some(ThinkingLevel::Low));
    assert_eq!(
        seen_turns.lock().unwrap().last(),
        Some(&(Some("o3-pro".into()), Some("low".into())))
    );

    // Case C: DelegateStart explicitly overrides ONLY `thinking` -> inherits default `model`.
    let child_partial_tid = call_delegate(serde_json::json!({
        "request_id": "req-wo012-partial-override",
        "prompt": "override thinking only",
        "harness": "codex",
        "thinking": "high"
    }));
    let child_partial = wait_child_submitted_and_completed(&child_partial_tid, &mut guard);
    assert_eq!(child_partial.model_id.as_deref(), Some("gpt-5.3-codex"));
    assert_eq!(child_partial.thinking_level, Some(ThinkingLevel::High));
    assert_eq!(
        seen_turns.lock().unwrap().last(),
        Some(&(Some("gpt-5.3-codex".into()), Some("high".into())))
    );

    // Case D: After clearing Codex defaults, omitted `model` & `thinking` smoothly fall back to `(None, None)`.
    handle
        .try_send(UiCommand::SetHarnessDefaults {
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
        })
        .unwrap();
    loop {
        if matches!(
            wait_event(&handle, &mut guard).event,
            CoreEvent::HarnessDefaultsUpdated { .. }
        ) {
            break;
        }
    }
    let child_fallback_tid = call_delegate(serde_json::json!({
        "request_id": "req-wo012-fallback-empty",
        "prompt": "fallback when no defaults set",
        "harness": "codex"
    }));
    let child_fallback = wait_child_submitted_and_completed(&child_fallback_tid, &mut guard);
    assert_eq!(child_fallback.model_id, None);
    assert_eq!(child_fallback.thinking_level, None);
    assert_eq!(seen_turns.lock().unwrap().last(), Some(&(None, None)));

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo026_local_delegate_start_inherits_skip_permissions_across_agy_codex_and_agy() {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::AtomicUsize;

    use crate::harness::agy::test_fixture::create_fake_agy_launch_config;
    use crate::model::{
        AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS, AGY_MODE_DEFAULT, CODEX_MODE_FULL_ACCESS,
    };

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo026-delegate-inherit-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-wo026-del");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");
    let agy_dir = dir.join("agy-state");

    let seen_codex_starts = Arc::new(Mutex::new(Vec::<(Option<String>, Option<String>)>::new()));
    let seen_codex_starts_c = Arc::clone(&seen_codex_starts);
    let codex_seq = Arc::new(AtomicUsize::new(1));
    let codex_factory: CodexClientFactory = Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let seen = Arc::clone(&seen_codex_starts_c);
        let counter = Arc::clone(&codex_seq);
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let msg: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                let method = msg["method"].as_str().unwrap_or("");
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => {
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": {
                                    "userAgent": "mock-codex/wo026",
                                    "codexHome": "C:\\mock",
                                    "platformFamily": "windows",
                                    "platformOs": "windows"
                                }
                            }),
                        );
                    }
                    "thread/start" => {
                        let approval = msg["params"]["approvalPolicy"].as_str().map(str::to_string);
                        let sandbox = msg["params"]["sandbox"].as_str().map(str::to_string);
                        seen.lock().unwrap().push((approval, sandbox));
                        let seq = counter.fetch_add(1, Ordering::Relaxed);
                        let native_id = format!("native-wo026-codex-{seq}");
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": {
                                    "thread": { "id": native_id },
                                    "model": msg["params"]["model"].as_str().unwrap_or("default"),
                                    "cwd": msg["params"]["cwd"]
                                }
                            }),
                        );
                    }
                    "turn/start" => {
                        let tid = msg["params"]["threadId"].as_str().unwrap().to_string();
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "turn": { "id": "turn-wo026", "status": "inProgress", "items": [] } }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": tid,
                                    "turn": { "id": "turn-wo026", "status": "completed", "items": [] }
                                }
                            }),
                        );
                    }
                    _ => {}
                }
                line.clear();
            }
        });
        Ok(CodexClient::from_io(s2c_read, c2s_write, None))
    });

    let seen_agy_launches = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));
    let seen_agy_launches_c = Arc::clone(&seen_agy_launches);
    let agy_dir_c = agy_dir.clone();
    let ws_c = workspace.clone();
    let agy_factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        seen_agy_launches_c
            .lock()
            .unwrap()
            .push((req.local_thread_id.clone(), req.require_skip_permissions));
        let (cfg, _) = create_fake_agy_launch_config(
            &agy_dir_c,
            req.cwd.as_deref().unwrap_or(&ws_c),
            false,
        );
        let cfg = cfg.with_skip_permissions(req.require_skip_permissions);
        AgyClient::spawn(&cfg)
    });

    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        Some(codex_factory),
        None,
        Some(agy_factory),
    );
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: workspace.to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_id = loop {
        if let CoreEvent::WorkspaceOpened { project, .. } = wait_event(&handle, &mut guard).event {
            break project.id;
        }
    };

    // Create two `agy` parent sessions: Parent Skip (`dangerously-skip-permissions`) & Parent Default (`default`).
    let create_agy_parent = |title: &str, mode: &str, guard: &mut EventSeqGuard| -> String {
        handle
            .try_send(UiCommand::CreateThread {
                workspace_id: ws_id.clone(),
                title: title.into(),
                harness: HarnessKind::Agy,
                model_id: None,
                thinking_level: None,
                native_session_id: None,
            })
            .unwrap();
        let tid = loop {
            if let CoreEvent::ThreadCreated { thread, .. } = wait_event(&handle, guard).event {
                break thread.id;
            }
        };
        handle
            .try_send(UiCommand::SetAgySessionMode {
                thread_id: tid.clone(),
                mode_id: mode.into(),
            })
            .unwrap();
        let dl = Instant::now() + Duration::from_secs(10);
        let mut confirmed = false;
        while Instant::now() < dl && !confirmed {
            match wait_event(&handle, guard).event {
                CoreEvent::SessionModeUpdated {
                    thread_id: t,
                    mode_id: m,
                } if t == tid && m == mode => {
                    confirmed = true;
                }
                CoreEvent::Error { operation, message } => {
                    panic!("SetAgySessionMode({mode}) failed: {operation}: {message}");
                }
                _ => {}
            }
        }
        assert!(confirmed, "expected parent mode {mode} confirmed");
        tid
    };

    let parent_skip_tid = create_agy_parent(
        "Parent Agy Skip",
        AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS,
        &mut guard,
    );
    let parent_default_tid = create_agy_parent("Parent Agy Default", AGY_MODE_DEFAULT, &mut guard);

    let call_delegate = |caller_tid: &str, args: serde_json::Value| -> String {
        let reply = match handle
            .control()
            .call(
                ControlRequest::ExecuteSessionTool {
                    caller_thread_id: caller_tid.to_string(),
                    harness: HarnessKind::Agy,
                    caller_principal: format!("agy:{caller_tid}"),
                    command: SessionControlCommand::DelegateStart,
                    arguments: args,
                },
                Duration::from_secs(10),
            )
            .expect("call DelegateStart")
        {
            ControlResponse::SessionToolResult(r) => r,
            other => panic!("expected SessionToolResult, got {other:?}"),
        };
        assert!(reply.ok, "DelegateStart failed: {:?}", reply.body);
        reply.body["delegation"]["child_thread_id"]
            .as_str()
            .expect("child_thread_id")
            .to_string()
    };

    let wait_child_done = |child_tid: &str,
                           guard: &mut EventSeqGuard|
     -> (ThreadSummary, Vec<String>) {
        let mut submitted: Option<ThreadSummary> = None;
        let mut completed = false;
        let mut modes = Vec::new();
        let dl = Instant::now() + Duration::from_secs(10);
        while Instant::now() < dl && (submitted.is_none() || !completed) {
            match wait_event(&handle, guard).event {
                CoreEvent::PromptSubmitted { thread, .. } if thread.id == child_tid => {
                    submitted = Some(thread);
                }
                CoreEvent::SessionModeUpdated { thread_id, mode_id } if thread_id == child_tid => {
                    modes.push(mode_id);
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id,
                    state: ThreadRunState::Completed,
                    ..
                } if thread_id == child_tid => {
                    completed = true;
                }
                CoreEvent::Error { operation, message } => {
                    panic!("child dispatch error: {operation}: {message}");
                }
                _ => {}
            }
        }
        assert!(completed, "child thread {child_tid} did not complete in time");
        (submitted.expect("child PromptSubmitted"), modes)
    };

    // 1. agy parent (`dangerously-skip-permissions`) -> codex child:
    //    persists canonical `codex-full-access` and passes `approvalPolicy: "never"`, `sandbox: "danger-full-access"`.
    let codex_skip_tid = call_delegate(
        &parent_skip_tid,
        serde_json::json!({
            "request_id": "req-wo026-agy-to-codex-skip",
            "prompt": "run delegated codex task without approval prompts",
            "harness": "codex"
        }),
    );
    let (codex_skip_summary, _) = wait_child_done(&codex_skip_tid, &mut guard);
    assert_eq!(
        codex_skip_summary.permission_mode.as_deref(),
        Some(CODEX_MODE_FULL_ACCESS)
    );
    assert_eq!(
        seen_codex_starts.lock().unwrap().last(),
        Some(&(
            Some("never".to_string()),
            Some("danger-full-access".to_string())
        ))
    );

    // 2. agy parent (`default`) -> codex child:
    //    must NOT escalate privileges (`permission_mode == None`, `approvalPolicy == None`, `sandbox == None`).
    let codex_default_tid = call_delegate(
        &parent_default_tid,
        serde_json::json!({
            "request_id": "req-wo026-agy-to-codex-default",
            "prompt": "run delegated codex task under default policy",
            "harness": "codex"
        }),
    );
    let (codex_default_summary, _) = wait_child_done(&codex_default_tid, &mut guard);
    assert_eq!(codex_default_summary.permission_mode, None);
    assert_eq!(
        seen_codex_starts.lock().unwrap().last(),
        Some(&(None, None))
    );

    // 3. agy parent (`dangerously-skip-permissions`) -> agy child:
    //    child inherits `dangerously-skip-permissions`, launches with `require_skip_permissions == true`,
    //    and confirms `dangerously-skip-permissions` without downgrading to `default`.
    let agy_child_tid = call_delegate(
        &parent_skip_tid,
        serde_json::json!({
            "request_id": "req-wo026-agy-to-agy-skip",
            "prompt": "run delegated agy child with inherited skip-permissions",
            "harness": "agy"
        }),
    );
    let (agy_child_summary, agy_child_modes) = wait_child_done(&agy_child_tid, &mut guard);
    assert_eq!(
        agy_child_summary.permission_mode.as_deref(),
        Some(AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
    );
    assert!(
        !agy_child_modes.iter().any(|m| m == AGY_MODE_DEFAULT),
        "delegated agy child must NOT emit `default`: {agy_child_modes:?}"
    );
    assert_eq!(
        agy_child_modes.last().map(String::as_str),
        Some(AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
    );
    assert!(
        seen_agy_launches
            .lock()
            .unwrap()
            .iter()
            .any(|(tid, req_skip)| tid == &agy_child_tid && *req_skip),
        "delegated agy child must launch with require_skip_permissions == true"
    );

    handle.shutdown();

    // Confirm SQLite persistence of delegated child permission_mode values.
    {
        let db = WorkbenchDb::open(&db_path).unwrap();
        assert_eq!(
            db.get_thread_permission_mode(&codex_skip_tid)
                .unwrap()
                .as_deref(),
            Some(CODEX_MODE_FULL_ACCESS)
        );
        assert_eq!(db.get_thread_permission_mode(&codex_default_tid).unwrap(), None);
        assert_eq!(
            db.get_thread_permission_mode(&agy_child_tid)
                .unwrap()
                .as_deref(),
            Some(AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo_088_codex_dirty_auto_permission_mode_never_escalates_to_full_access() {
    use std::io::{BufRead, BufReader, Write};
    use crate::model::AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo088-dirty-auto-{}",
        unix_epoch_ms()
    ));
    let ws = dir.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let db_path = dir.join("workbench.db");

    let seen_starts = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let seen_turns = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let starts_c = Arc::clone(&seen_starts);
    let turns_c = Arc::clone(&seen_turns);

    let codex_factory: CodexClientFactory = Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let starts_srv = Arc::clone(&starts_c);
        let turns_srv = Arc::clone(&turns_c);
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let mut seq = 0u32;
            let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let msg: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                let method = msg["method"].as_str().unwrap_or("");
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": {
                                "userAgent": "mock-codex/0.177.0",
                                "codexHome": "C:\\codex",
                                "platformFamily": "windows",
                                "platformOs": "windows"
                            }
                        }),
                    ),
                    "initialized" => {}
                    "thread/start" => {
                        seq += 1;
                        starts_srv.lock().unwrap().push(msg["params"].clone());
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "thread": { "id": format!("codex-dirty-{seq}") } }
                            }),
                        );
                    }
                    "turn/start" => {
                        let tid = msg["params"]["threadId"].as_str().unwrap().to_string();
                        turns_srv.lock().unwrap().push(msg["params"].clone());
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "turn": { "id": "turn-dirty", "status": "inProgress", "items": [] } }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/completed",
                                "params": { "threadId": tid, "turn": { "id": "turn-dirty", "status": "completed", "items": [] } }
                            }),
                        );
                    }
                    _ => {}
                }
                line.clear();
            }
        });
        Ok(CodexClient::from_io(s2c_read, c2s_write, None))
    });

    // Seed two Codex threads: one with dirty bare `"auto"`, one with legacy `"dangerously-skip-permissions"`.
    let (ws_id, dirty_auto_tid, legacy_skip_tid) = {
        let mut db = WorkbenchDb::open(&db_path).unwrap();
        let now = unix_epoch_ms();
        let proj = db
            .open_or_create_project(&ws.to_string_lossy(), now)
            .unwrap();
        let t_auto = db
            .create_thread(&proj.id, "Dirty Auto", HarnessKind::Codex, None, None, None, now)
            .unwrap();
        db.update_thread_permission_mode(&t_auto.id, Some("auto"), now)
            .unwrap();
        let t_skip = db
            .create_thread(&proj.id, "Legacy Skip", HarnessKind::Codex, None, None, None, now)
            .unwrap();
        db.update_thread_permission_mode(
            &t_skip.id,
            Some(AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS),
            now,
        )
        .unwrap();
        (proj.id, t_auto.id, t_skip.id)
    };

    let handle = CoreRuntime::spawn_file_with_codex_factory(
        db_path.clone(),
        CoreRuntimeConfig::default().with_control_pipe(false),
        codex_factory,
    );
    let mut guard = EventSeqGuard::new();

    for (tid, prompt) in [
        (&dirty_auto_tid, "run under dirty auto"),
        (&legacy_skip_tid, "run under legacy skip"),
    ] {
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: Some(tid.clone()),
                content: prompt.into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let dl = Instant::now() + Duration::from_secs(8);
        while Instant::now() < dl {
            if matches!(
                wait_event(&handle, &mut guard).event,
                CoreEvent::ThreadStateUpdated {
                    state: ThreadRunState::Completed,
                    ..
                }
            ) {
                break;
            }
        }
    }

    handle.shutdown();

    let starts = seen_starts.lock().unwrap().clone();
    let turns = seen_turns.lock().unwrap().clone();
    assert_eq!(starts.len(), 2);
    assert_eq!(turns.len(), 2);

    // Dirty bare "auto" MUST NOT escalate to approvalPolicy:"never" or sandbox:"danger-full-access".
    assert!(starts[0].get("approvalPolicy").is_none());
    assert!(starts[0].get("sandbox").is_none());
    assert!(turns[0].get("approvalPolicy").is_none());
    assert!(turns[0].get("sandboxPolicy").is_none());

    // Legacy "dangerously-skip-permissions" continues mapping cleanly to full-access.
    assert_eq!(starts[1]["approvalPolicy"], "never");
    assert_eq!(starts[1]["sandbox"], "danger-full-access");
    assert_eq!(turns[1]["approvalPolicy"], "never");
    assert_eq!(
        turns[1]["sandboxPolicy"],
        serde_json::json!({ "type": "dangerFullAccess" })
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo_093_b3_codex_parent_delegation_blocks_dirty_auto_and_propagates_canonical_full_access() {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::AtomicUsize;

    use crate::harness::agy::test_fixture::create_fake_agy_launch_config;
    use crate::model::{
        AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS, CODEX_MODE_AUTO, CODEX_MODE_FULL_ACCESS,
    };

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo093-b3-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-wo093-b3");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");
    let agy_dir = dir.join("agy-state");

    let seen_codex_starts = Arc::new(Mutex::new(Vec::<(Option<String>, Option<String>)>::new()));
    let seen_codex_starts_c = Arc::clone(&seen_codex_starts);
    let codex_seq = Arc::new(AtomicUsize::new(1));
    let codex_factory: CodexClientFactory = Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let seen = Arc::clone(&seen_codex_starts_c);
        let counter = Arc::clone(&codex_seq);
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let msg: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                let method = msg["method"].as_str().unwrap_or("");
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": {
                                "userAgent": "mock-codex/wo093",
                                "codexHome": "C:\\mock",
                                "platformFamily": "windows",
                                "platformOs": "windows"
                            }
                        }),
                    ),
                    "thread/start" => {
                        let approval = msg["params"]["approvalPolicy"].as_str().map(str::to_string);
                        let sandbox = msg["params"]["sandbox"].as_str().map(str::to_string);
                        seen.lock().unwrap().push((approval, sandbox));
                        let seq = counter.fetch_add(1, Ordering::Relaxed);
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "thread": { "id": format!("native-wo093-codex-{seq}") } }
                            }),
                        );
                    }
                    "turn/start" => {
                        let tid = msg["params"]["threadId"].as_str().unwrap().to_string();
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "turn": { "id": "turn-wo093", "status": "inProgress", "items": [] } }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/completed",
                                "params": { "threadId": tid, "turn": { "id": "turn-wo093", "status": "completed", "items": [] } }
                            }),
                        );
                    }
                    _ => {}
                }
                line.clear();
            }
        });
        Ok(CodexClient::from_io(s2c_read, c2s_write, None))
    });

    let seen_agy_launches = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));
    let seen_agy_launches_c = Arc::clone(&seen_agy_launches);
    let agy_dir_c = agy_dir.clone();
    let ws_c = workspace.clone();
    let agy_factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        seen_agy_launches_c
            .lock()
            .unwrap()
            .push((req.local_thread_id.clone(), req.require_skip_permissions));
        let (cfg, _) = create_fake_agy_launch_config(
            &agy_dir_c,
            req.cwd.as_deref().unwrap_or(&ws_c),
            false,
        );
        let cfg = cfg.with_skip_permissions(req.require_skip_permissions);
        AgyClient::spawn(&cfg)
    });

    // Seed three Codex parent threads directly in SQLite:
    // dirty bare `"auto"`, canonical `"codex-auto"`, and canonical `"codex-full-access"`.
    let (parent_dirty_auto, parent_codex_auto, parent_codex_full) = {
        let mut db = WorkbenchDb::open(&db_path).unwrap();
        let now = unix_epoch_ms();
        let proj = db
            .open_or_create_project(&workspace.to_string_lossy(), now)
            .unwrap();
        let p1 = db
            .create_thread(&proj.id, "Codex Dirty Auto", HarnessKind::Codex, None, None, None, now)
            .unwrap();
        db.update_thread_permission_mode(&p1.id, Some("auto"), now)
            .unwrap();
        let p2 = db
            .create_thread(&proj.id, "Codex Auto", HarnessKind::Codex, None, None, None, now)
            .unwrap();
        db.update_thread_permission_mode(&p2.id, Some(CODEX_MODE_AUTO), now)
            .unwrap();
        let p3 = db
            .create_thread(&proj.id, "Codex Full", HarnessKind::Codex, None, None, None, now)
            .unwrap();
        db.update_thread_permission_mode(&p3.id, Some(CODEX_MODE_FULL_ACCESS), now)
            .unwrap();
        (p1.id, p2.id, p3.id)
    };

    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        Some(codex_factory),
        None,
        Some(agy_factory),
    );
    let mut guard = EventSeqGuard::new();

    let call_delegate = |caller_tid: &str, args: serde_json::Value| -> String {
        let reply = match handle
            .control()
            .call(
                ControlRequest::ExecuteSessionTool {
                    caller_thread_id: caller_tid.to_string(),
                    harness: HarnessKind::Codex,
                    caller_principal: format!("codex:{caller_tid}"),
                    command: SessionControlCommand::DelegateStart,
                    arguments: args,
                },
                Duration::from_secs(10),
            )
            .expect("call DelegateStart")
        {
            ControlResponse::SessionToolResult(r) => r,
            other => panic!("expected SessionToolResult, got {other:?}"),
        };
        assert!(reply.ok, "DelegateStart failed: {:?}", reply.body);
        reply.body["delegation"]["child_thread_id"]
            .as_str()
            .expect("child_thread_id")
            .to_string()
    };

    let wait_child_done = |child_tid: &str, guard: &mut EventSeqGuard| -> ThreadSummary {
        let mut submitted: Option<ThreadSummary> = None;
        let mut completed = false;
        let dl = Instant::now() + Duration::from_secs(10);
        while Instant::now() < dl && (submitted.is_none() || !completed) {
            match wait_event(&handle, guard).event {
                CoreEvent::PromptSubmitted { thread, .. } if thread.id == child_tid => {
                    submitted = Some(thread);
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id,
                    state: ThreadRunState::Completed,
                    ..
                } if thread_id == child_tid => {
                    completed = true;
                }
                CoreEvent::Error { operation, message } => {
                    panic!("child dispatch error: {operation}: {message}");
                }
                _ => {}
            }
        }
        assert!(completed, "child thread {child_tid} did not complete in time");
        submitted.expect("child PromptSubmitted")
    };

    // 1. Codex parent with dirty bare `"auto"` MUST NOT escalate Codex or Agy child.
    let child_from_dirty_codex = call_delegate(
        &parent_dirty_auto,
        serde_json::json!({
            "request_id": "req-wo093-dirty-to-codex",
            "prompt": "dirty auto to codex",
            "harness": "codex"
        }),
    );
    let summary_dirty_codex = wait_child_done(&child_from_dirty_codex, &mut guard);
    assert_eq!(summary_dirty_codex.permission_mode, None);
    assert_eq!(seen_codex_starts.lock().unwrap().last(), Some(&(None, None)));

    let child_from_dirty_agy = call_delegate(
        &parent_dirty_auto,
        serde_json::json!({
            "request_id": "req-wo093-dirty-to-agy",
            "prompt": "dirty auto to agy",
            "harness": "agy"
        }),
    );
    let summary_dirty_agy = wait_child_done(&child_from_dirty_agy, &mut guard);
    assert_eq!(summary_dirty_agy.permission_mode, None);
    assert!(
        seen_agy_launches
            .lock()
            .unwrap()
            .iter()
            .any(|(tid, req_skip)| tid == &child_from_dirty_agy && !*req_skip),
        "Codex dirty bare auto parent must NOT launch Agy child with skip-permissions"
    );

    // 2. Codex parent with `"codex-auto"` MUST NOT escalate child to full-access.
    let child_from_codex_auto = call_delegate(
        &parent_codex_auto,
        serde_json::json!({
            "request_id": "req-wo093-auto-to-codex",
            "prompt": "codex-auto to codex",
            "harness": "codex"
        }),
    );
    let summary_codex_auto = wait_child_done(&child_from_codex_auto, &mut guard);
    assert_eq!(summary_codex_auto.permission_mode, None);

    // 3. Codex parent with canonical `"codex-full-access"` propagates to Codex & Agy children.
    let child_from_full_codex = call_delegate(
        &parent_codex_full,
        serde_json::json!({
            "request_id": "req-wo093-full-to-codex",
            "prompt": "codex-full-access to codex",
            "harness": "codex"
        }),
    );
    let summary_full_codex = wait_child_done(&child_from_full_codex, &mut guard);
    assert_eq!(
        summary_full_codex.permission_mode.as_deref(),
        Some(CODEX_MODE_FULL_ACCESS)
    );
    assert_eq!(
        seen_codex_starts.lock().unwrap().last(),
        Some(&(
            Some("never".to_string()),
            Some("danger-full-access".to_string())
        ))
    );

    let child_from_full_agy = call_delegate(
        &parent_codex_full,
        serde_json::json!({
            "request_id": "req-wo093-full-to-agy",
            "prompt": "codex-full-access to agy",
            "harness": "agy"
        }),
    );
    let summary_full_agy = wait_child_done(&child_from_full_agy, &mut guard);
    assert_eq!(
        summary_full_agy.permission_mode.as_deref(),
        Some(AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
    );
    assert!(
        seen_agy_launches
            .lock()
            .unwrap()
            .iter()
            .any(|(tid, req_skip)| tid == &child_from_full_agy && *req_skip),
        "Codex full-access parent must propagate skip-permissions to Agy child"
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
