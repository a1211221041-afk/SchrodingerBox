use super::super::*;
use super::wait_event;
use crate::model::{InteractionResolution, WorkbenchStore};

#[test]
fn pi_core_runtime_4_extension_ui_types_single_reply_inbox_sync_and_cold_resume() {
    use crate::harness::pi::test_fixture::create_fake_pi_launch_config;
    use std::sync::atomic::AtomicUsize;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-pi-4ui-cold-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-pi");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");

    let pi_dir = dir.join("pi-state");
    let spawn_count = Arc::new(AtomicUsize::new(0));
    let resumed_with_session_file = Arc::new(Mutex::new(Vec::<Option<PathBuf>>::new()));

    let make_pi_factory = |pi_dir: PathBuf,
                           ws: PathBuf,
                           spawns: Arc<AtomicUsize>,
                           seen_files: Arc<Mutex<Vec<Option<PathBuf>>>>|
     -> PiClientFactory {
        Arc::new(move |req: &PiSessionLaunchRequest| {
            spawns.fetch_add(1, Ordering::SeqCst);
            seen_files.lock().unwrap().push(req.session_file.clone());
            let (cfg, _) = create_fake_pi_launch_config(
                &pi_dir,
                req.cwd.as_deref().unwrap_or(&ws),
                req.session_file.as_deref(),
                false,
            );
            PiClient::spawn(&cfg)
        })
    };

    let pi_factory = make_pi_factory(
        pi_dir.clone(),
        workspace.clone(),
        Arc::clone(&spawn_count),
        Arc::clone(&resumed_with_session_file),
    );

    let handle = CoreRuntime::spawn_file_with_factories(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        None,
        Some(pi_factory),
    );
    let mut guard = EventSeqGuard::new();
    let mut store = WorkbenchStore::empty_for_persistence();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: workspace.to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, projects } => {
            let id = project.id.clone();
            store.apply_workspace_opened(project, projects);
            id
        }
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    store.set_new_thread_harness(HarnessKind::Pi);
    assert_eq!(store.active_harness(), HarnessKind::Pi);

    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "ALL_FOUR_UI".into(),
            harness: HarnessKind::Pi,
            model_id: Some("anthropic/claude-sonnet-4".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut thread_id = String::new();
    let mut persisted_session_id = None;
    let mut persisted_session_file = None;
    let mut resolved_ui_count = 0usize;
    let mut saw_editor_multiline = false;
    let mut saw_final_text = String::new();

    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        let ev = wait_event(&handle, &mut guard).event;
        match ev {
            CoreEvent::PromptSubmitted {
                thread,
                user_item,
                created_new_thread,
                origin,
            } => {
                thread_id = thread.id.clone();
                store.apply_prompt_submitted(thread, user_item, created_new_thread, &origin);
            }
            CoreEvent::NativeSessionUpdated {
                native_session_id, ..
            } => {
                persisted_session_id = native_session_id;
            }
            CoreEvent::NativeSessionFileUpdated {
                thread_id: tid,
                native_session_file,
            } => {
                persisted_session_file = native_session_file.clone();
                store.apply_native_session_file_updated(&tid, native_session_file);
            }
            CoreEvent::ModelsLoaded { harness, models } => {
                store.apply_models_loaded(harness, models);
            }
            CoreEvent::ThinkingLevelsLoaded { harness, levels } => {
                store.apply_thinking_levels_loaded(harness, levels);
            }
            CoreEvent::InteractionRequested {
                updated_thread,
                item,
            } => {
                let iid = item.item.interaction_id().unwrap().to_string();
                store.apply_interaction_requested(updated_thread, item.clone());
                assert_eq!(
                    store.pending_interaction_count(),
                    1,
                    "sidebar inbox badge must reflect active Pi extension_ui_request"
                );

                if let TranscriptItem::Interaction { card, .. } = &item.item {
                    match &card.payload {
                        crate::model::InteractionPayload::Approval(detail) => {
                            assert_eq!(detail.target, crate::model::ApprovalTargetKind::Confirm);
                            // Send twice to verify atomic single-consume write-back!
                            handle
                                .try_send(UiCommand::ResolveApproval {
                                    thread_id: thread_id.clone(),
                                    interaction_id: iid.clone(),
                                    approved: true,
                                    note: None,
                                })
                                .unwrap();
                            handle
                                .try_send(UiCommand::ResolveApproval {
                                    thread_id: thread_id.clone(),
                                    interaction_id: iid,
                                    approved: false,
                                    note: Some("duplicate must be ignored".into()),
                                })
                                .unwrap();
                        }
                        crate::model::InteractionPayload::Question(detail) => {
                            if !detail.options.is_empty() {
                                handle
                                    .try_send(UiCommand::ResolveQuestion {
                                        thread_id: thread_id.clone(),
                                        interaction_id: iid.clone(),
                                        selected_options: vec!["opt-1".into()],
                                        free_text: None,
                                    })
                                    .unwrap();
                                handle
                                    .try_send(UiCommand::ResolveQuestion {
                                        thread_id: thread_id.clone(),
                                        interaction_id: iid,
                                        selected_options: vec!["opt-0".into()],
                                        free_text: None,
                                    })
                                    .unwrap();
                            } else if detail.multiline {
                                saw_editor_multiline = true;
                                assert_eq!(detail.draft_free_text, "line1\nline2");
                                handle
                                    .try_send(UiCommand::ResolveQuestion {
                                        thread_id: thread_id.clone(),
                                        interaction_id: iid,
                                        selected_options: Vec::new(),
                                        free_text: Some("line1\nline2\nfinal".into()),
                                    })
                                    .unwrap();
                            } else {
                                handle
                                    .try_send(UiCommand::ResolveQuestion {
                                        thread_id: thread_id.clone(),
                                        interaction_id: iid,
                                        selected_options: Vec::new(),
                                        free_text: Some("012".into()),
                                    })
                                    .unwrap();
                            }
                        }
                    }
                }
            }
            CoreEvent::InteractionResolved {
                updated_thread,
                interaction_id,
                resolution,
            } => {
                store.apply_interaction_resolved(updated_thread, &interaction_id, resolution);
                assert_eq!(
                    store.pending_interaction_count(),
                    0,
                    "inbox badge must decrement immediately after Pi UI resolution"
                );
                resolved_ui_count += 1;
            }
            CoreEvent::TranscriptItemUpserted { item, .. } => {
                if let TranscriptItem::AssistantMessage { content, .. } = &item.item {
                    saw_final_text = content.clone();
                }
            }
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } => break,
            _ => {}
        }
    }

    assert_eq!(resolved_ui_count, 4);
    assert!(saw_editor_multiline);
    assert!(saw_final_text.contains("confirm=true"));
    assert!(saw_final_text.contains("select=stable"));
    assert!(saw_final_text.contains("input=012"));
    assert!(saw_final_text.contains(r#"editor="line1\nline2\nfinal""#));
    assert!(persisted_session_id.is_some());
    let sf = persisted_session_file.expect("native_session_file must be persisted");
    assert_eq!(store.native_session_file_for(&thread_id), Some(sf.as_str()));

    // Verify strictly 4 extension_ui_response wire frames (zero duplicates!).
    let log_content = std::fs::read_to_string(pi_dir.join("wire-log.jsonl")).unwrap();
    let ui_resp_count = log_content
        .lines()
        .filter(|l| l.contains(r#""type":"extension_ui_response""#))
        .count();
    assert_eq!(ui_resp_count, 4, "duplicate extension_ui_response written to Pi");

    handle.shutdown();

    // Cold restart: reopen the exact same SQLite DB and verify `--session <native_session_file>` resume!
    let pi_factory2 = make_pi_factory(
        pi_dir.clone(),
        workspace.clone(),
        Arc::clone(&spawn_count),
        Arc::clone(&resumed_with_session_file),
    );
    let handle2 = CoreRuntime::spawn_file_with_factories(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        None,
        Some(pi_factory2),
    );
    let mut guard2 = EventSeqGuard::new();
    handle2
        .try_send(UiCommand::LoadInitialState {
            thread_page_size: 20,
        })
        .unwrap();
    match wait_event(&handle2, &mut guard2).event {
        CoreEvent::InitialStateLoaded(snap) => {
            assert_eq!(
                snap.native_session_files
                    .get(&thread_id)
                    .map(String::as_str),
                Some(sf.as_str())
            );
        }
        other => panic!("expected InitialStateLoaded, got {other:?}"),
    }

    handle2
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(thread_id.clone()),
            content: "冷重启后继续追问".into(),
            harness: HarnessKind::Pi,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    loop {
        if let CoreEvent::ThreadStateUpdated {
            state: ThreadRunState::Completed,
            ..
        } = wait_event(&handle2, &mut guard2).event
        {
            break;
        }
    }

    let seen = resumed_with_session_file.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0], None);
    assert_eq!(seen[1], Some(PathBuf::from(&sf)));
    drop(seen);

    handle2.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pi_stop_turn_and_crash_auto_settle_pending_ui_without_affecting_coexisting_codex() {
    use crate::harness::pi::test_fixture::create_fake_pi_launch_config;
    use std::io::{BufRead as _, BufReader, Write as _};

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-codex-pi-coexist-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("shared-ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");
    let pi_dir = dir.join("pi-state");

    // Fake Codex in-memory stdio server
    let codex_factory: CodexClientFactory = Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let mut turn_n = 0usize;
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
                let method = msg["method"].as_str().unwrap_or("");
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": { "userAgent": "codex-coexist/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                        }),
                    ),
                    "initialized" => {}
                    "thread/start" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": { "thread": { "id": "codex-coexist-1" }, "model": "gpt-5.3-codex" }
                        }),
                    ),
                    "turn/start" => {
                        turn_n += 1;
                        let turn_id = format!("codex-turn-{turn_n}");
                        let prompt = msg["params"]["input"][0]["text"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "turn": { "id": turn_id, "status": "inProgress", "items": [] } }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "item/completed",
                                "params": {
                                    "threadId": "codex-coexist-1",
                                    "turnId": turn_id,
                                    "item": { "id": format!("codex-msg-{turn_n}"), "type": "agentMessage", "text": format!("Codex正常响应#{turn_n}: {prompt}") }
                                }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": "codex-coexist-1",
                                    "turn": { "id": turn_id, "status": "completed", "items": [], "durationMs": 15 }
                                }
                            }),
                        );
                    }
                    _ => {}
                }
            }
        });
        Ok(CodexClient::from_io(s2c_read, c2s_write, None))
    });

    let pi_dir_clone = pi_dir.clone();
    let ws_clone = workspace.clone();
    let pi_factory: PiClientFactory = Arc::new(move |req: &PiSessionLaunchRequest| {
        let sub_dir = pi_dir_clone.join(&req.local_thread_id);
        let (cfg, _) = create_fake_pi_launch_config(
            &sub_dir,
            req.cwd.as_deref().unwrap_or(&ws_clone),
            req.session_file.as_deref(),
            false,
        );
        PiClient::spawn(&cfg)
    });

    let handle = CoreRuntime::spawn_file_with_factories(
        db_path,
        CoreRuntimeConfig::default(),
        Some(codex_factory),
        Some(pi_factory),
    );
    let mut guard = EventSeqGuard::new();
    let mut store = WorkbenchStore::empty_for_persistence();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: workspace.to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, projects } => {
            let id = project.id.clone();
            store.apply_workspace_opened(project, projects);
            id
        }
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    // 1. Start a Codex thread in `shared-ws`.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "Codex 首轮探测".into(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-5.3-codex".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut codex_tid = String::new();
    loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted {
                thread,
                user_item,
                created_new_thread,
                origin,
            } => {
                codex_tid = thread.id.clone();
                store.apply_prompt_submitted(thread, user_item, created_new_thread, &origin);
            }
            CoreEvent::ThreadStateUpdated {
                thread_id,
                state: ThreadRunState::Completed,
                turn_metrics,
            } if thread_id == codex_tid => {
                store.apply_thread_state_updated(
                    &thread_id,
                    ThreadRunState::Completed,
                    turn_metrics,
                );
                break;
            }
            _ => {}
        }
    }

    // 2. Start Pi thread #1 in the SAME workspace with WAIT_ABORT_UI, then StopTurn -> auto-settle!
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "WAIT_ABORT_UI".into(),
            harness: HarnessKind::Pi,
            model_id: Some("anthropic/claude-sonnet-4".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut pi_tid_1 = String::new();
    loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted {
                thread,
                user_item,
                created_new_thread,
                origin,
            } => {
                pi_tid_1 = thread.id.clone();
                store.apply_prompt_submitted(thread, user_item, created_new_thread, &origin);
            }
            CoreEvent::ModelsLoaded { harness, models } => {
                store.apply_models_loaded(harness, models);
            }
            CoreEvent::ThinkingLevelsLoaded { harness, levels } => {
                store.apply_thinking_levels_loaded(harness, levels);
            }
            CoreEvent::InteractionRequested {
                updated_thread,
                item,
            } => {
                store.apply_interaction_requested(updated_thread, item);
                break;
            }
            _ => {}
        }
    }
    assert_eq!(store.pending_interaction_count(), 1);

    handle
        .try_send(UiCommand::StopTurn {
            thread_id: pi_tid_1.clone(),
        })
        .unwrap();
    let mut saw_pi1_settled = false;
    let mut saw_pi1_stopped = false;
    while !(saw_pi1_settled && saw_pi1_stopped) {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::InteractionResolved {
                updated_thread,
                interaction_id,
                resolution,
            } if updated_thread.id == pi_tid_1 => {
                assert!(matches!(resolution, InteractionResolution::Settled { .. }));
                store.apply_interaction_resolved(updated_thread, &interaction_id, resolution);
                saw_pi1_settled = true;
            }
            CoreEvent::TurnStopped {
                updated_thread,
                notice_item,
                ..
            } if updated_thread.id == pi_tid_1 => {
                store.apply_turn_stopped(updated_thread, notice_item);
                saw_pi1_stopped = true;
            }
            _ => {}
        }
    }
    assert_eq!(store.pending_interaction_count(), 0);

    // 3. Start Pi thread #2 with CRASH_ON_UI -> process exits abnormally, auto-settles UI card
    //    with transcript notice and zero inbox leaks!
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "CRASH_ON_UI".into(),
            harness: HarnessKind::Pi,
            model_id: Some("anthropic/claude-sonnet-4".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut pi_tid_2 = String::new();
    let mut saw_crash_settled = false;
    let mut saw_crash_notice = false;
    let crash_deadline = Instant::now() + Duration::from_secs(10);
    while !(saw_crash_settled && saw_crash_notice) && Instant::now() < crash_deadline {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted {
                thread,
                user_item,
                created_new_thread,
                origin,
            } => {
                pi_tid_2 = thread.id.clone();
                store.apply_prompt_submitted(thread, user_item, created_new_thread, &origin);
            }
            CoreEvent::InteractionRequested {
                updated_thread,
                item,
            } => {
                store.apply_interaction_requested(updated_thread, item);
                assert_eq!(store.pending_interaction_count(), 1);
            }
            CoreEvent::InteractionResolved {
                updated_thread,
                interaction_id,
                resolution,
            } if updated_thread.id == pi_tid_2 => {
                assert!(matches!(
                    resolution,
                    InteractionResolution::Settled { ref reason } if reason.contains("断开")
                ));
                store.apply_interaction_resolved(updated_thread, &interaction_id, resolution);
                saw_crash_settled = true;
            }
            CoreEvent::TranscriptItemAppended { thread_id, item }
                if thread_id == pi_tid_2 =>
            {
                if let TranscriptItem::SystemNotice { content, .. } = &item.item
                    && content.contains("Pi RPC 进程已退出")
                    && content.contains("自动结清 1 项挂起交互")
                {
                    saw_crash_notice = true;
                }
            }
            _ => {}
        }
    }
    assert!(saw_crash_settled && saw_crash_notice);
    assert_eq!(store.pending_interaction_count(), 0);

    // 4. Coexisting Codex thread MUST stay completely unaffected after Pi crash!
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(codex_tid.clone()),
            content: "Pi 崩溃后校验 Codex 零干扰".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut codex_reply_2 = String::new();
    loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::TranscriptItemUpserted { thread_id, item }
                if thread_id == codex_tid =>
            {
                if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                    codex_reply_2 = content;
                }
            }
            CoreEvent::ThreadStateUpdated {
                thread_id,
                state: ThreadRunState::Completed,
                ..
            } if thread_id == codex_tid => break,
            _ => {}
        }
    }
    assert!(codex_reply_2.contains("Codex正常响应#2"));

    // 5. Verify Codex + Pi coexist under the SAME workspace and composer model lists switch dynamically.
    assert_eq!(store.thread_count_for_workspace(&store.active_workspace_id), 3);
    assert!(store.select_thread(&codex_tid, None));
    assert_eq!(store.active_harness(), HarnessKind::Codex);
    assert!(
        store
            .active_available_models()
            .iter()
            .all(|m| m.harness == HarnessKind::Codex)
    );
    assert!(store.select_thread(&pi_tid_1, None));
    assert_eq!(store.active_harness(), HarnessKind::Pi);
    assert!(
        store
            .active_available_models()
            .iter()
            .all(|m| m.harness == HarnessKind::Pi)
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pi_rejects_mismatched_cwd_jsonl_session_file_before_spawning_subprocess() {
    use std::sync::atomic::AtomicUsize;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-pi-bad-cwd-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let ws_a = dir.join("ws-a");
    let ws_b = dir.join("ws-b");
    std::fs::create_dir_all(&ws_a).unwrap();
    std::fs::create_dir_all(&ws_b).unwrap();

    let bad_session_file = dir.join("wrong-cwd.jsonl");
    std::fs::write(
        &bad_session_file,
        format!(
            "{{\"type\":\"session\",\"version\":3,\"id\":\"pi-bad-1\",\"cwd\":\"{}\"}}\n",
            ws_b.to_string_lossy().replace('\\', "\\\\")
        ),
    )
    .unwrap();

    let db_path = dir.join("workbench.db");
    let thread_id = {
        let mut db = WorkbenchDb::open(&db_path).unwrap();
        let now = unix_epoch_ms();
        let ws = db
            .open_or_create_project(&ws_a.to_string_lossy(), now)
            .unwrap();
        let thr = db
            .create_thread(&ws.id, "损坏 cwd 的 Pi 会话", HarnessKind::Pi, None, None, None, now)
            .unwrap();
        db.update_thread_native_session_with_file(
            &thr.id,
            Some("pi-bad-1"),
            Some(&bad_session_file.to_string_lossy()),
            now,
        )
        .unwrap();
        (ws.id, thr.id)
    };

    let spawn_count = Arc::new(AtomicUsize::new(0));
    let spawn_count_f = Arc::clone(&spawn_count);
    let pi_factory: PiClientFactory = Arc::new(move |_| {
        spawn_count_f.fetch_add(1, Ordering::SeqCst);
        Err(HarnessError::new("should never spawn when header validation fails"))
    });

    let handle = CoreRuntime::spawn_file_with_factories(
        db_path,
        CoreRuntimeConfig::default(),
        None,
        Some(pi_factory),
    );
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: thread_id.0,
            thread_id: Some(thread_id.1),
            content: "尝试冷续不一致 cwd 的会话".into(),
            harness: HarnessKind::Pi,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    loop {
        if let CoreEvent::Error { operation, message } = wait_event(&handle, &mut guard).event
            && operation == "PiSubmitPrompt"
        {
            assert!(message.contains("JSONL v3") || message.contains("cwd"), "{message}");
            break;
        }
    }
    assert_eq!(
        spawn_count.load(Ordering::SeqCst),
        0,
        "invalid JSONL v3 header must fail fast BEFORE spawning Pi subprocess"
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r012_pi_cold_restart_missing_message_id_preserves_prior_assistant_and_thinking_cards() {
    use crate::harness::pi::test_fixture::create_fake_pi_launch_config;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-r012-missing-msgid-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-r012");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");
    let pi_dir = dir.join("pi-state");

    let make_factory = |pi_dir: PathBuf, ws: PathBuf| -> PiClientFactory {
        Arc::new(move |req: &PiSessionLaunchRequest| {
            let (cfg, _) = create_fake_pi_launch_config(
                &pi_dir,
                req.cwd.as_deref().unwrap_or(&ws),
                req.session_file.as_deref(),
                false,
            );
            PiClient::spawn(&cfg)
        })
    };

    // Turn 1: `message_start` omits `id`/`responseId`, producing fallback assistant & thinking IDs.
    let (ws_id, thread_id) = {
        let handle = CoreRuntime::spawn_file_with_factories(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            None,
            Some(make_factory(pi_dir.clone(), workspace.clone())),
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: workspace.to_string_lossy().into_owned(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, .. } => project.id,
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "NO_MSG_ID 第1轮消息".into(),
                harness: HarnessKind::Pi,
                model_id: Some("anthropic/claude-sonnet-4".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut tid = String::new();
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted { thread, .. } => tid = thread.id,
                CoreEvent::ThreadStateUpdated {
                    state: ThreadRunState::Completed,
                    ..
                } => break,
                _ => {}
            }
        }
        handle.shutdown();
        (ws_id, tid)
    };

    // Turn 2 after full cold restart: `message_start` again omits `id`/`responseId`;
    // SQLite MUST preserve BOTH turn 1 and turn 2 assistant replies & thinking cards.
    {
        let handle = CoreRuntime::spawn_file_with_factories(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            None,
            Some(make_factory(pi_dir.clone(), workspace.clone())),
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(thread_id.clone()),
                content: "NO_MSG_ID 第2轮消息".into(),
                harness: HarnessKind::Pi,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        loop {
            if let CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } = wait_event(&handle, &mut guard).event
            {
                break;
            }
        }
        handle.shutdown();
    }

    let db = WorkbenchDb::open(&db_path).expect("reopen sqlite db");
    let tail = db.load_transcript_tail(&thread_id, 40).expect("load tail");

    let assistant_msgs: Vec<(String, String)> = tail
        .items
        .iter()
        .filter_map(|s| match &s.item {
            TranscriptItem::AssistantMessage { id, content, .. } => {
                Some((id.clone(), content.clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        assistant_msgs.len(),
        2,
        "turn 2 must not overwrite turn 1 assistant message in SQLite: {assistant_msgs:?}"
    );
    assert_ne!(assistant_msgs[0].0, assistant_msgs[1].0);
    assert!(assistant_msgs.iter().any(|(_, c)| c.contains("回复:NO_MSG_ID 第1轮消息")));
    assert!(assistant_msgs.iter().any(|(_, c)| c.contains("回复:NO_MSG_ID 第2轮消息")));

    let thinking_cards: Vec<(String, String)> = tail
        .items
        .iter()
        .filter_map(|s| match &s.item {
            TranscriptItem::ToolCall(rec) if rec.tool_name == "reasoning" => {
                let detail = match &rec.payload {
                    ToolPayload::Text { detail } => detail.clone(),
                    _ => String::new(),
                };
                Some((rec.id.clone(), detail))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        thinking_cards.len(),
        2,
        "turn 2 must not overwrite turn 1 thinking card in SQLite: {thinking_cards:?}"
    );
    assert_ne!(thinking_cards[0].0, thinking_cards[1].0);
    assert!(thinking_cards.iter().any(|(_, d)| d.contains("思考:NO_MSG_ID 第1轮消息")));
    assert!(thinking_cards.iter().any(|(_, d)| d.contains("思考:NO_MSG_ID 第2轮消息")));

    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r012_pi_reused_peer_extension_ui_request_id_survives_multi_turn_and_cold_restart() {
    use crate::harness::pi::test_fixture::create_fake_pi_launch_config;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-r012-reuse-uiid-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-r012-ui");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");
    let pi_dir = dir.join("pi-state");

    let make_factory = |pi_dir: PathBuf, ws: PathBuf| -> PiClientFactory {
        Arc::new(move |req: &PiSessionLaunchRequest| {
            let (cfg, _) = create_fake_pi_launch_config(
                &pi_dir,
                req.cwd.as_deref().unwrap_or(&ws),
                req.session_file.as_deref(),
                false,
            );
            PiClient::spawn(&cfg)
        })
    };

    let mut seen_local_iids = Vec::new();
    let (ws_id, thread_id) = {
        let handle = CoreRuntime::spawn_file_with_factories(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            None,
            Some(make_factory(pi_dir.clone(), workspace.clone())),
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: workspace.to_string_lossy().into_owned(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, .. } => project.id,
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        let mut tid = String::new();
        for (turn_label, approve) in [("REPEAT_UI_ID turn1", true), ("REPEAT_UI_ID turn2", false)]
        {
            handle
                .try_send(UiCommand::SubmitPrompt {
                    workspace_id: ws_id.clone(),
                    thread_id: (!tid.is_empty()).then(|| tid.clone()),
                    content: turn_label.into(),
                    harness: HarnessKind::Pi,
                    model_id: Some("anthropic/claude-sonnet-4".into()),
                    thinking_level: Some(ThinkingLevel::High),
                    origin: SubmitOrigin::default(),
                    references: Vec::new(),
                })
                .unwrap();

            let mut reply = String::new();
            loop {
                match wait_event(&handle, &mut guard).event {
                    CoreEvent::PromptSubmitted { thread, .. } => tid = thread.id,
                    CoreEvent::InteractionRequested { item, .. } => {
                        let iid = item.item.interaction_id().unwrap().to_string();
                        seen_local_iids.push(iid.clone());
                        handle
                            .try_send(UiCommand::ResolveApproval {
                                thread_id: tid.clone(),
                                interaction_id: iid,
                                approved: approve,
                                note: None,
                            })
                            .unwrap();
                    }
                    CoreEvent::TranscriptItemUpserted { item, .. } => {
                        if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                            reply = content;
                        }
                    }
                    CoreEvent::Error { operation, message } => {
                        panic!("unexpected CoreEvent::Error({operation}): {message}");
                    }
                    CoreEvent::ThreadStateUpdated {
                        state: ThreadRunState::Completed,
                        ..
                    } => break,
                    _ => {}
                }
            }
            assert!(
                reply.contains(&format!("confirmed={approve}")),
                "expected confirmed={approve} for {turn_label}, got: {reply}"
            );
        }

        handle.shutdown();
        (ws_id, tid)
    };

    // Turn 3 after cold restart on SAME SQLite DB, again reusing peer `req.id == "ui-1"`.
    {
        let handle = CoreRuntime::spawn_file_with_factories(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            None,
            Some(make_factory(pi_dir.clone(), workspace.clone())),
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(thread_id.clone()),
                content: "REPEAT_UI_ID turn3".into(),
                harness: HarnessKind::Pi,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut reply = String::new();
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::InteractionRequested { item, .. } => {
                    let iid = item.item.interaction_id().unwrap().to_string();
                    seen_local_iids.push(iid.clone());
                    handle
                        .try_send(UiCommand::ResolveApproval {
                            thread_id: thread_id.clone(),
                            interaction_id: iid,
                            approved: true,
                            note: None,
                        })
                        .unwrap();
                }
                CoreEvent::TranscriptItemUpserted { item, .. } => {
                    if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                        reply = content;
                    }
                }
                CoreEvent::Error { operation, message } => {
                    panic!("unexpected CoreEvent::Error({operation}): {message}");
                }
                CoreEvent::ThreadStateUpdated {
                    state: ThreadRunState::Completed,
                    ..
                } => break,
                _ => {}
            }
        }
        assert!(reply.contains("confirmed=true"), "got: {reply}");
        handle.shutdown();
    }

    // Verify all 3 local interaction IDs are unique, persisted in SQLite, and wire responses
    // echoed the original peer id `"ui-1"` with decisions [true, false, true].
    let unique_iids: HashSet<&String> = seen_local_iids.iter().collect();
    assert_eq!(seen_local_iids.len(), 3);
    assert_eq!(unique_iids.len(), 3);

    let db = WorkbenchDb::open(&db_path).expect("reopen sqlite db");
    let tail = db.load_transcript_tail(&thread_id, 40).expect("load tail");
    let persisted_interactions: Vec<String> = tail
        .items
        .iter()
        .filter_map(|s| match &s.item {
            TranscriptItem::Interaction { card, .. } => Some(card.id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(persisted_interactions, seen_local_iids);

    let wire_log = std::fs::read_to_string(pi_dir.join("wire-log.jsonl")).unwrap();
    let responses: Vec<serde_json::Value> = wire_log
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["type"].as_str() == Some("extension_ui_response"))
        .collect();
    assert_eq!(responses.len(), 3);
    assert!(responses.iter().all(|v| v["id"].as_str() == Some("ui-1")));
    let confirmed_flags: Vec<Option<bool>> = responses
        .iter()
        .map(|v| v["confirmed"].as_bool())
        .collect();
    assert_eq!(confirmed_flags, vec![Some(true), Some(false), Some(true)]);

    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn m2_03_pi_cold_resume_strictly_asserts_native_session_id_and_rejects_mismatch() {
    use crate::harness::pi::test_fixture::create_fake_pi_launch_config;
    use crate::process::ProcessJob;
    use std::sync::atomic::AtomicUsize;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-m203-sid-assert-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-sid");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");
    let pi_dir = dir.join("pi-state");

    // 1. Create a normal Pi session and complete turn 1 to persist native_session_id + JSONL v3 file.
    let (ws_id, thread_id, orig_sid, orig_file) = {
        let pi_dir_c = pi_dir.clone();
        let ws_c = workspace.clone();
        let factory: PiClientFactory = Arc::new(move |req: &PiSessionLaunchRequest| {
            let (cfg, _) = create_fake_pi_launch_config(
                &pi_dir_c,
                req.cwd.as_deref().unwrap_or(&ws_c),
                req.session_file.as_deref(),
                false,
            );
            PiClient::spawn(&cfg)
        });
        let handle = CoreRuntime::spawn_file_with_factories(
            db_path.clone(),
            CoreRuntimeConfig::default().with_pi_idle_reclaim_timeout(None),
            None,
            Some(factory),
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: workspace.to_string_lossy().into_owned(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, .. } => project.id,
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "M2-03 首轮建立原会话".into(),
                harness: HarnessKind::Pi,
                model_id: Some("anthropic/claude-sonnet-4".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut tid = String::new();
        let mut sid = String::new();
        let mut sfile = String::new();
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted { thread, .. } => tid = thread.id,
                CoreEvent::NativeSessionUpdated {
                    native_session_id: Some(id),
                    ..
                } => sid = id,
                CoreEvent::NativeSessionFileUpdated {
                    native_session_file: Some(f),
                    ..
                } => sfile = f,
                CoreEvent::ThreadStateUpdated {
                    state: ThreadRunState::Completed,
                    ..
                } => break,
                _ => {}
            }
        }
        assert!(!sid.is_empty());
        assert!(PathBuf::from(&sfile).is_file());
        handle.shutdown();
        (ws_id, tid, sid, sfile)
    };

    // 2a. Tamper JSONL header `id` -> must fail fast BEFORE spawning Pi subprocess.
    let original_jsonl = std::fs::read_to_string(&orig_file).unwrap();
    let tampered_jsonl = original_jsonl.replacen(&orig_sid, "pi-tampered-header-id", 1);
    std::fs::write(&orig_file, &tampered_jsonl).unwrap();
    {
        let spawns = Arc::new(AtomicUsize::new(0));
        let spawns_f = Arc::clone(&spawns);
        let factory: PiClientFactory = Arc::new(move |_| {
            spawns_f.fetch_add(1, Ordering::SeqCst);
            Err(HarnessError::new("must not spawn on header sessionId mismatch"))
        });
        let handle = CoreRuntime::spawn_file_with_factories(
            db_path.clone(),
            CoreRuntimeConfig::default().with_pi_idle_reclaim_timeout(None),
            None,
            Some(factory),
        );
        let mut guard = EventSeqGuard::new();
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: Some(thread_id.clone()),
                content: "尝试冷续被篡改文件头的会话".into(),
                harness: HarnessKind::Pi,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        loop {
            if let CoreEvent::Error { operation, message } = wait_event(&handle, &mut guard).event
                && operation == "PiSubmitPrompt"
            {
                assert!(
                    message.contains("不一致") || message.contains(&orig_sid),
                    "expected sessionId mismatch error, got: {message}"
                );
                break;
            }
        }
        assert_eq!(spawns.load(Ordering::SeqCst), 0);
        handle.shutdown();
    }
    // Restore authentic JSONL v3 file.
    std::fs::write(&orig_file, &original_jsonl).unwrap();

    // 2b. Live Pi subprocess returns a mismatched `sessionId` from `get_state` -> CoreWorker
    //     must immediately terminate the Job Object (0 survivors), emit error, and preserve SQLite id.
    {
        let spawned_job: Arc<Mutex<Option<Arc<ProcessJob>>>> = Arc::new(Mutex::new(None));
        let spawned_job_f = Arc::clone(&spawned_job);
        let pi_dir_c = pi_dir.clone();
        let ws_c = workspace.clone();
        let factory: PiClientFactory = Arc::new(move |req: &PiSessionLaunchRequest| {
            let (mut cfg, _) = create_fake_pi_launch_config(
                &pi_dir_c,
                req.cwd.as_deref().unwrap_or(&ws_c),
                req.session_file.as_deref(),
                false,
            );
            cfg.env.push((
                "FAKE_PI_OVERRIDE_SESSION_ID".to_string(),
                "pi-wrong-server-id".to_string(),
            ));
            let client = PiClient::spawn(&cfg)?;
            *spawned_job_f.lock().unwrap() = client.job();
            Ok(client)
        });
        let handle = CoreRuntime::spawn_file_with_factories(
            db_path.clone(),
            CoreRuntimeConfig::default().with_pi_idle_reclaim_timeout(None),
            None,
            Some(factory),
        );
        let mut guard = EventSeqGuard::new();
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: Some(thread_id.clone()),
                content: "校验服务端 get_state sessionId 不一致即终止".into(),
                harness: HarnessKind::Pi,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        loop {
            if let CoreEvent::Error { operation, message } = wait_event(&handle, &mut guard).event
                && operation == "PiSubmitPrompt"
            {
                assert!(
                    message.contains(&orig_sid) && message.contains("pi-wrong-server-id"),
                    "expected explicit mismatch error naming expected & actual ids, got: {message}"
                );
                break;
            }
        }
        let job = spawned_job
            .lock()
            .unwrap()
            .clone()
            .expect("subprocess job captured");
        assert!(
            job.alive_pids().expect("query job").is_empty(),
            "mismatched Pi subprocess must be terminated immediately with 0 Job survivors"
        );
        handle.shutdown();

        // SQLite MUST still hold the original native_session_id (never silently overwritten).
        let db = WorkbenchDb::open(&db_path).unwrap();
        let meta = db
            .get_thread_metadata(&thread_id, unix_epoch_ms())
            .unwrap()
            .unwrap();
        assert_eq!(meta.native_session_id.as_deref(), Some(orig_sid.as_str()));
    }

    // 2c. Authentic cold resume succeeds with strict sessionId match and records resume latency.
    {
        let pi_dir_c = pi_dir.clone();
        let ws_c = workspace.clone();
        let factory: PiClientFactory = Arc::new(move |req: &PiSessionLaunchRequest| {
            assert_eq!(
                req.session_file.as_deref(),
                Some(PathBuf::from(&orig_file).as_path())
            );
            let (cfg, _) = create_fake_pi_launch_config(
                &pi_dir_c,
                req.cwd.as_deref().unwrap_or(&ws_c),
                req.session_file.as_deref(),
                false,
            );
            PiClient::spawn(&cfg)
        });
        let handle = CoreRuntime::spawn_file_with_factories(
            db_path.clone(),
            CoreRuntimeConfig::default().with_pi_idle_reclaim_timeout(None),
            None,
            Some(factory),
        );
        let mut guard = EventSeqGuard::new();
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(thread_id.clone()),
                content: "M2-03 正常冷续原会话".into(),
                harness: HarnessKind::Pi,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let mut saw_resume_report = false;
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::ProcessReclaimUpdated(report)
                    if report.harness == HarnessKind::Pi
                        && report.last_resume_latency_ms.is_some() =>
                {
                    assert_eq!(
                        report.last_resumed_session_id.as_deref(),
                        Some(orig_sid.as_str())
                    );
                    saw_resume_report = true;
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id: tid,
                    state: ThreadRunState::Completed,
                    ..
                } if tid == thread_id => break,
                _ => {}
            }
        }
        assert!(saw_resume_report, "cold resume must emit Pi resume latency report");
        handle.shutdown();
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn m2_03_pi_empty_session_preserves_and_restores_model_and_thinking_across_cold_restart() {
    use crate::harness::pi::test_fixture::create_fake_pi_launch_config;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-m203-empty-cfg-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-empty-cfg");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");
    let pi_dir = dir.join("pi-state");

    let make_factory = |pi_dir: PathBuf, ws: PathBuf| -> PiClientFactory {
        Arc::new(move |req: &PiSessionLaunchRequest| {
            let (cfg, _) = create_fake_pi_launch_config(
                &pi_dir,
                req.cwd.as_deref().unwrap_or(&ws),
                req.session_file.as_deref(),
                false,
            );
            PiClient::spawn(&cfg)
        })
    };

    // 1. Create an empty Pi session, switch to custom model + Max(xhigh) thinking, send ZERO messages.
    let (ws_id, thread_id, orig_sid, orig_file) = {
        let handle = CoreRuntime::spawn_file_with_factories(
            db_path.clone(),
            CoreRuntimeConfig::default().with_pi_idle_reclaim_timeout(None),
            None,
            Some(make_factory(pi_dir.clone(), workspace.clone())),
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: workspace.to_string_lossy().into_owned(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, .. } => project.id,
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        handle
            .try_send(UiCommand::CreateThread {
                workspace_id: ws_id.clone(),
                title: "空 Pi 会话配置保留".into(),
                harness: HarnessKind::Pi,
                model_id: Some("anthropic/claude-sonnet-4".into()),
                thinking_level: Some(ThinkingLevel::High),
                native_session_id: None,
            })
            .unwrap();
        let tid = match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadCreated { thread, .. } => thread.id,
            other => panic!("expected ThreadCreated, got {other:?}"),
        };

        handle
            .try_send(UiCommand::PreparePiSession {
                thread_id: tid.clone(),
            })
            .unwrap();
        let mut sid = String::new();
        let mut sfile = String::new();
        while sid.is_empty() || sfile.is_empty() {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::NativeSessionUpdated {
                    native_session_id: Some(id),
                    ..
                } => sid = id,
                CoreEvent::NativeSessionFileUpdated {
                    native_session_file: Some(f),
                    ..
                } => sfile = f,
                _ => {}
            }
        }

        // Switch custom model & thinking level on the empty Pi session (still 0 messages).
        handle
            .try_send(UiCommand::UpdateThreadConfig {
                thread_id: tid.clone(),
                model_id: Some("openai/gpt-5.3-codex".into()),
                thinking_level: Some(ThinkingLevel::Max),
            })
            .unwrap();
        loop {
            if let CoreEvent::ThreadConfigUpdated {
                thread_id: t,
                model_id,
                thinking_level,
            } = wait_event(&handle, &mut guard).event
                && t == tid
            {
                assert_eq!(model_id.as_deref(), Some("openai/gpt-5.3-codex"));
                assert_eq!(thinking_level, Some(ThinkingLevel::Max));
                break;
            }
        }

        handle.shutdown();
        (ws_id, tid, sid, sfile)
    };

    // Verify the JSONL v3 file on disk is empty (0 message entries) and recorded the custom config.
    let inspected = inspect_pi_session_file(
        PathBuf::from(&orig_file).as_path(),
        Some(&orig_sid),
        Some(&workspace.to_string_lossy()),
    )
    .expect("empty JSONL v3 file validates");
    assert!(inspected.is_empty_session);
    assert_eq!(inspected.message_entry_count, 0);
    let empty_cfg = inspected
        .empty_config
        .expect("empty_config extracted from JSONL v3");
    assert_eq!(empty_cfg.model_ref().as_deref(), Some("openai/gpt-5.3-codex"));
    assert_eq!(empty_cfg.thinking_level.as_deref(), Some("xhigh"));

    // Clear SQLite model/thinking to prove JSONL v3 alone can restore & resync SQLite on cold resume!
    {
        let mut db = WorkbenchDb::open(&db_path).unwrap();
        db.update_thread_config(&thread_id, None, None, unix_epoch_ms())
            .unwrap();
    }

    // Clear wire log before cold restart so we can inspect exact cold-resume RPC calls.
    let wire_log_path = pi_dir.join("wire-log.jsonl");
    let _ = std::fs::remove_file(&wire_log_path);

    // 2. Cold restart: PreparePiSession resumes the empty session, restores model/thinking via
    //    set_model/set_thinking_level, resyncs SQLite, and subsequent first prompt runs with
    //    `openai/gpt-5.3-codex|xhigh` on the EXACT same native session ID!
    {
        let handle = CoreRuntime::spawn_file_with_factories(
            db_path.clone(),
            CoreRuntimeConfig::default().with_pi_idle_reclaim_timeout(None),
            None,
            Some(make_factory(pi_dir.clone(), workspace.clone())),
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::PreparePiSession {
                thread_id: thread_id.clone(),
            })
            .unwrap();
        let mut saw_config_resynced = false;
        let mut saw_resumed_report = false;
        while !(saw_config_resynced && saw_resumed_report) {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::ThreadConfigUpdated {
                    thread_id: t,
                    model_id,
                    thinking_level,
                } if t == thread_id => {
                    assert_eq!(model_id.as_deref(), Some("openai/gpt-5.3-codex"));
                    assert_eq!(thinking_level, Some(ThinkingLevel::Max));
                    saw_config_resynced = true;
                }
                CoreEvent::ProcessReclaimUpdated(report)
                    if report.harness == HarnessKind::Pi
                        && report.last_resumed_session_id.as_deref()
                            == Some(orig_sid.as_str()) =>
                {
                    assert!(report.message.contains("空会话"));
                    saw_resumed_report = true;
                }
                CoreEvent::Error { operation, message } => {
                    panic!("unexpected error in {operation}: {message}");
                }
                _ => {}
            }
        }

        // Verify set_model & set_thinking_level were explicitly issued to restore empty-session state.
        let log = std::fs::read_to_string(&wire_log_path).unwrap();
        assert!(
            log.contains(r#""type":"set_model""#)
                && log.contains(r#""modelId":"gpt-5.3-codex""#),
            "expected set_model restoration on empty session cold resume, log: {log}"
        );
        assert!(
            log.contains(r#""type":"set_thinking_level""#)
                && log.contains(r#""level":"xhigh""#),
            "expected set_thinking_level restoration on empty session cold resume, log: {log}"
        );

        // Now send first prompt without explicit model/thinking override -> must keep custom config!
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(thread_id.clone()),
                content: "空会话冷续后首条消息".into(),
                harness: HarnessKind::Pi,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let mut reply = String::new();
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::TranscriptItemUpserted {
                    thread_id: t,
                    item,
                } if t == thread_id => {
                    if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                        reply = content;
                    }
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id: t,
                    state: ThreadRunState::Completed,
                    ..
                } if t == thread_id => break,
                _ => {}
            }
        }
        assert!(
            reply.contains("Pi(openai/gpt-5.3-codex|xhigh)"),
            "empty session must retain custom model & thinking after cold resume, got: {reply}"
        );

        handle.shutdown();
    }

    let db = WorkbenchDb::open(&db_path).unwrap();
    let meta = db
        .get_thread_metadata(&thread_id, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta.native_session_id.as_deref(), Some(orig_sid.as_str()));
    assert_eq!(meta.model_id.as_deref(), Some("openai/gpt-5.3-codex"));
    assert_eq!(meta.thinking_level, Some(ThinkingLevel::Max));

    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn m2_04_pi_auto_idle_reclaim_empty_session_zero_job_survivors_and_cold_resume() {
    use crate::harness::pi::test_fixture::create_fake_pi_launch_config;
    use crate::process::ProcessJob;
    use std::sync::atomic::AtomicUsize;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-m204-empty-auto-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-auto-empty");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");
    let pi_dir = dir.join("pi-state");

    let spawn_count = Arc::new(AtomicUsize::new(0));
    let spawn_count_f = Arc::clone(&spawn_count);
    let first_job: Arc<Mutex<Option<Arc<ProcessJob>>>> = Arc::new(Mutex::new(None));
    let first_job_f = Arc::clone(&first_job);
    let pi_dir_c = pi_dir.clone();
    let ws_c = workspace.clone();

    let factory: PiClientFactory = Arc::new(move |req: &PiSessionLaunchRequest| {
        let n = spawn_count_f.fetch_add(1, Ordering::SeqCst) + 1;
        let (mut cfg, _) = create_fake_pi_launch_config(
            &pi_dir_c,
            req.cwd.as_deref().unwrap_or(&ws_c),
            req.session_file.as_deref(),
            false,
        );
        if n == 1 {
            // Spawn a real grandchild inside the same Windows Job Object to prove full-tree drain.
            cfg.env
                .push(("FAKE_PI_SPAWN_GRANDCHILD".to_string(), "1".to_string()));
        }
        let client = PiClient::spawn(&cfg)?;
        if n == 1 {
            let job = client.job().expect("Job Object attached");
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if job.alive_pids().map(|p| p.len()).unwrap_or(0) >= 2 {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            *first_job_f.lock().unwrap() = Some(job);
        }
        Ok(client)
    });

    let handle = CoreRuntime::spawn_file_with_factories(
        db_path.clone(),
        CoreRuntimeConfig::default()
            .with_pi_idle_reclaim_timeout(Some(Duration::from_millis(160))),
        None,
        Some(factory),
    );
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: workspace.to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    handle
        .try_send(UiCommand::CreateThread {
            workspace_id: ws_id.clone(),
            title: "边界1：空 Pi 会话自动空闲回收".into(),
            harness: HarnessKind::Pi,
            model_id: Some("openai/gpt-5.3-codex".into()),
            thinking_level: Some(ThinkingLevel::Max),
            native_session_id: None,
        })
        .unwrap();
    let thread_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::ThreadCreated { thread, .. } => thread.id,
        other => panic!("expected ThreadCreated, got {other:?}"),
    };

    handle
        .try_send(UiCommand::PreparePiSession {
            thread_id: thread_id.clone(),
        })
        .unwrap();

    let mut orig_sid = String::new();
    let mut saw_auto_reclaimed = false;
    let auto_deadline = Instant::now() + Duration::from_secs(8);
    while !saw_auto_reclaimed && Instant::now() < auto_deadline {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::NativeSessionUpdated {
                native_session_id: Some(sid),
                ..
            } => orig_sid = sid,
            CoreEvent::ProcessReclaimUpdated(report)
                if report.harness == HarnessKind::Pi
                    && report.phase == ReclaimPhase::Reclaimed =>
            {
                assert!(report.auto_triggered, "must be triggered automatically by idle timer");
                assert_eq!(report.alive_child_processes, 0);
                assert!(!report.process_running);
                saw_auto_reclaimed = true;
            }
            _ => {}
        }
    }
    assert!(!orig_sid.is_empty());
    assert!(
        saw_auto_reclaimed,
        "empty Pi session must be automatically reclaimed after idle threshold"
    );
    let job1 = first_job.lock().unwrap().clone().expect("job1 captured");
    assert!(
        job1.alive_pids().expect("query job1").is_empty(),
        "Job Object (root + grandchild) must have 0 survivors after auto idle reclaim"
    );
    assert_eq!(spawn_count.load(Ordering::SeqCst), 1);

    // Now submit the first message -> cold-resumes the exact same native_session_id and
    // preserves custom model & thinking level!
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(thread_id.clone()),
            content: "自动回收后冷续首条消息".into(),
            harness: HarnessKind::Pi,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut reply = String::new();
    let mut resumed_sid = None;
    let mut resume_latency = None;
    loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ProcessReclaimUpdated(report)
                if report.harness == HarnessKind::Pi
                    && report.last_resume_latency_ms.is_some() =>
            {
                resumed_sid = report.last_resumed_session_id;
                resume_latency = report.last_resume_latency_ms;
            }
            CoreEvent::TranscriptItemUpserted {
                thread_id: t,
                item,
            } if t == thread_id => {
                if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                    reply = content;
                }
            }
            CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state: ThreadRunState::Completed,
                ..
            } if t == thread_id => break,
            _ => {}
        }
    }
    assert_eq!(spawn_count.load(Ordering::SeqCst), 2);
    assert_eq!(resumed_sid.as_deref(), Some(orig_sid.as_str()));
    assert!(resume_latency.is_some());
    assert!(
        reply.contains("Pi(openai/gpt-5.3-codex|xhigh)"),
        "expected preserved empty-session config after auto reclaim + cold resume, got: {reply}"
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn m2_04_pi_pending_extension_ui_request_blocks_auto_and_manual_reclaim_until_resolved() {
    use crate::harness::pi::test_fixture::create_fake_pi_launch_config;
    use crate::process::ProcessJob;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-m204-ui-block-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-ui-block");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");
    let pi_dir = dir.join("pi-state");

    type PidJobSlot = Arc<Mutex<Option<(u32, Arc<ProcessJob>)>>>;
    let captured_job: PidJobSlot = Arc::new(Mutex::new(None));
    let captured_job_f = Arc::clone(&captured_job);
    let pi_dir_c = pi_dir.clone();
    let ws_c = workspace.clone();

    let factory: PiClientFactory = Arc::new(move |req: &PiSessionLaunchRequest| {
        let (cfg, _) = create_fake_pi_launch_config(
            &pi_dir_c,
            req.cwd.as_deref().unwrap_or(&ws_c),
            req.session_file.as_deref(),
            false,
        );
        let client = PiClient::spawn(&cfg)?;
        let pid = client.root_pid().expect("root pid");
        let job = client.job().expect("job handle");
        *captured_job_f.lock().unwrap() = Some((pid, job));
        Ok(client)
    });

    let handle = CoreRuntime::spawn_file_with_factories(
        db_path,
        CoreRuntimeConfig::default()
            .with_pi_idle_reclaim_timeout(Some(Duration::from_millis(150))),
        None,
        Some(factory),
    );
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: workspace.to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: None,
            content: "WAIT_UI_RECLAIM_BLOCK".into(),
            harness: HarnessKind::Pi,
            model_id: Some("anthropic/claude-sonnet-4".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut thread_id = String::new();
    let mut interaction_id = String::new();
    while interaction_id.is_empty() {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => thread_id = thread.id,
            CoreEvent::InteractionRequested { item, .. } => {
                interaction_id = item.item.interaction_id().unwrap().to_string();
            }
            _ => {}
        }
    }
    let (root_pid, job) = captured_job.lock().unwrap().clone().expect("job captured");
    assert!(job.alive_pids().unwrap().contains(&root_pid));

    // 1. Wait for automatic idle-reclaim timer -> MUST be hard-blocked by PendingInteractions!
    let mut saw_auto_blocked = false;
    let auto_block_deadline = Instant::now() + Duration::from_secs(5);
    while !saw_auto_blocked && Instant::now() < auto_block_deadline {
        if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
            && report.harness == HarnessKind::Pi
            && report.phase == ReclaimPhase::Blocked
            && report.auto_triggered
        {
            let kinds: Vec<ReclaimBlockerKind> =
                report.blockers.iter().map(|b| b.kind).collect();
            assert!(
                kinds.contains(&ReclaimBlockerKind::PendingInteractions),
                "auto reclaim must report PendingInteractions blocker, got: {kinds:?}"
            );
            assert!(report.process_running);
            saw_auto_blocked = true;
        }
    }
    assert!(saw_auto_blocked, "auto idle reclaim must be blocked while extension_ui_request is pending");
    assert!(
        job.alive_pids().unwrap().contains(&root_pid),
        "Pi process MUST stay alive after auto reclaim block"
    );

    // 2. Manual reclaim while interaction is pending -> MUST ALSO be hard-blocked!
    handle
        .try_send(UiCommand::ReclaimIdleProcess {
            harness: HarnessKind::Pi,
        })
        .unwrap();
    let mut saw_manual_blocked = false;
    let manual_deadline = Instant::now() + Duration::from_secs(5);
    while !saw_manual_blocked && Instant::now() < manual_deadline {
        if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
            && report.harness == HarnessKind::Pi
            && report.phase == ReclaimPhase::Blocked
            && !report.auto_triggered
        {
            let kinds: Vec<ReclaimBlockerKind> =
                report.blockers.iter().map(|b| b.kind).collect();
            assert!(
                kinds.contains(&ReclaimBlockerKind::PendingInteractions),
                "manual reclaim must report PendingInteractions blocker, got: {kinds:?}"
            );
            assert!(report.process_running);
            saw_manual_blocked = true;
        }
    }
    assert!(saw_manual_blocked);
    assert!(
        job.alive_pids().unwrap().contains(&root_pid),
        "Pi process MUST stay alive after manual reclaim block"
    );

    // 3. Resolve the pending extension_ui_request -> turn finishes -> auto idle reclaim succeeds!
    handle
        .try_send(UiCommand::ResolveApproval {
            thread_id: thread_id.clone(),
            interaction_id,
            approved: true,
            note: None,
        })
        .unwrap();

    let mut saw_completed = false;
    let mut saw_auto_reclaimed = false;
    let settle_deadline = Instant::now() + Duration::from_secs(8);
    while !(saw_completed && saw_auto_reclaimed) && Instant::now() < settle_deadline {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state: ThreadRunState::Completed,
                ..
            } if t == thread_id => saw_completed = true,
            CoreEvent::ProcessReclaimUpdated(report)
                if report.harness == HarnessKind::Pi
                    && report.phase == ReclaimPhase::Reclaimed =>
            {
                assert!(report.auto_triggered);
                assert_eq!(report.alive_child_processes, 0);
                saw_auto_reclaimed = true;
            }
            _ => {}
        }
    }
    assert!(saw_completed && saw_auto_reclaimed);
    assert!(
        job.alive_pids().unwrap().is_empty(),
        "Job Object must drain to 0 survivors once interaction settles and idle timeout fires"
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn m2_04_pi_mid_reclaim_prompt_buffers_drains_job_to_zero_resumes_and_records_latency() {
    use crate::harness::pi::test_fixture::create_fake_pi_launch_config;
    use crate::process::ProcessJob;
    use std::sync::atomic::AtomicUsize;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-m204-mid-reclaim-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-mid-reclaim");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");
    let pi_dir = dir.join("pi-state");

    let spawn_count = Arc::new(AtomicUsize::new(0));
    let spawn_count_f = Arc::clone(&spawn_count);
    let first_job: Arc<Mutex<Option<Arc<ProcessJob>>>> = Arc::new(Mutex::new(None));
    let first_job_f = Arc::clone(&first_job);
    let seen_session_files: Arc<Mutex<Vec<Option<PathBuf>>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_sf_f = Arc::clone(&seen_session_files);
    let pi_dir_c = pi_dir.clone();
    let ws_c = workspace.clone();

    let factory: PiClientFactory = Arc::new(move |req: &PiSessionLaunchRequest| {
        let n = spawn_count_f.fetch_add(1, Ordering::SeqCst) + 1;
        seen_sf_f.lock().unwrap().push(req.session_file.clone());
        let (mut cfg, _) = create_fake_pi_launch_config(
            &pi_dir_c,
            req.cwd.as_deref().unwrap_or(&ws_c),
            req.session_file.as_deref(),
            false,
        );
        if n == 1 {
            // Keep a measurable 280ms graceful-shutdown window + real grandchild in Job Object
            // so SubmitPrompt arrives strictly mid-Reclaiming!
            cfg.env
                .push(("FAKE_PI_EXIT_DELAY_MS".to_string(), "280".to_string()));
            cfg.env
                .push(("FAKE_PI_SPAWN_GRANDCHILD".to_string(), "1".to_string()));
        }
        let client = PiClient::spawn(&cfg)?;
        if n == 1 {
            let job = client.job().expect("job1 handle");
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if job.alive_pids().map(|p| p.len()).unwrap_or(0) >= 2 {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            *first_job_f.lock().unwrap() = Some(job);
        }
        Ok(client)
    });

    let handle = CoreRuntime::spawn_file_with_factories(
        db_path,
        CoreRuntimeConfig::default().with_pi_idle_reclaim_timeout(None),
        None,
        Some(factory),
    );
    let mut guard = EventSeqGuard::new();
    let mut store = WorkbenchStore::empty_for_persistence();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: workspace.to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, projects } => {
            let id = project.id.clone();
            store.apply_workspace_opened(project, projects);
            id
        }
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    // 1. Run turn 1 to establish native Pi session & JSONL v3 file.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "回收前首轮建立会话".into(),
            harness: HarnessKind::Pi,
            model_id: Some("anthropic/claude-sonnet-4".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut thread_id = String::new();
    let mut orig_sid = String::new();
    let mut orig_file = String::new();
    loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted {
                thread,
                user_item,
                created_new_thread,
                origin,
            } => {
                thread_id = thread.id.clone();
                store.apply_prompt_submitted(thread, user_item, created_new_thread, &origin);
            }
            CoreEvent::NativeSessionUpdated {
                thread_id: t,
                native_session_id,
            } => {
                if let Some(ref id) = native_session_id {
                    orig_sid = id.clone();
                }
                store.apply_native_session_updated(&t, native_session_id);
            }
            CoreEvent::NativeSessionFileUpdated {
                thread_id: t,
                native_session_file,
            } => {
                if let Some(ref f) = native_session_file {
                    orig_file = f.clone();
                }
                store.apply_native_session_file_updated(&t, native_session_file);
            }
            CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state: ThreadRunState::Completed,
                turn_metrics,
            } if t == thread_id => {
                store.apply_thread_state_updated(
                    &t,
                    ThreadRunState::Completed,
                    turn_metrics,
                );
                break;
            }
            _ => {}
        }
    }
    assert!(!orig_sid.is_empty());
    assert_eq!(spawn_count.load(Ordering::SeqCst), 1);
    let job1 = first_job.lock().unwrap().clone().expect("job1 captured");
    assert!(job1.alive_pids().unwrap().len() >= 2);

    // 2. Begin Pi reclaim; as soon as `Reclaiming` report arrives, immediately send a new prompt!
    handle
        .try_send(UiCommand::ReclaimIdleProcess {
            harness: HarnessKind::Pi,
        })
        .unwrap();

    loop {
        if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
            && report.harness == HarnessKind::Pi
            && report.phase == ReclaimPhase::Reclaiming
        {
            store.apply_process_reclaim_updated(report);
            break;
        }
    }

    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(thread_id.clone()),
            content: "回收途中暂存恢复验证消息".into(),
            harness: HarnessKind::Pi,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut saw_queued_during_reclaim = false;
    let mut saw_reclaimed_zero = false;
    let mut saw_resumed_with_latency = false;
    let mut final_reply = String::new();
    let deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < deadline {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ProcessReclaimUpdated(report) if report.harness == HarnessKind::Pi => {
                if report.phase == ReclaimPhase::Reclaiming && report.queued_prompts == 1 {
                    // Must still be single process while buffering mid-reclaim!
                    assert_eq!(spawn_count.load(Ordering::SeqCst), 1);
                    saw_queued_during_reclaim = true;
                } else if report.phase == ReclaimPhase::Reclaimed {
                    assert_eq!(report.alive_child_processes, 0);
                    assert!(
                        job1.alive_pids().unwrap().is_empty(),
                        "old Job Object must have 0 survivors before cold-resuming queued prompt"
                    );
                    saw_reclaimed_zero = true;
                } else if report.phase == ReclaimPhase::Idle
                    && let Some(latency_ms) = report.last_resume_latency_ms
                {
                    assert_eq!(
                        report.last_resumed_session_id.as_deref(),
                        Some(orig_sid.as_str())
                    );
                    assert!(
                        latency_ms >= 10,
                        "resume_latency_ms should measure real mid-reclaim wait + cold restart, got {latency_ms}"
                    );
                    saw_resumed_with_latency = true;
                }
                store.apply_process_reclaim_updated(report);
            }
            CoreEvent::TranscriptItemUpserted {
                thread_id: t,
                item,
            } if t == thread_id => {
                if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                    final_reply = content;
                }
            }
            CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state: ThreadRunState::Completed,
                ..
            } if t == thread_id && saw_reclaimed_zero => break,
            _ => {}
        }
    }

    assert!(saw_queued_during_reclaim, "prompt must be buffered while Pi is Reclaiming");
    assert!(saw_reclaimed_zero, "old Pi Job Object must drain to zero PIDs");
    assert!(saw_resumed_with_latency, "cold resume must emit resume_latency_ms");
    assert!(
        final_reply.contains("回收途中暂存恢复验证消息"),
        "buffered prompt must execute on resumed native Pi session, got: {final_reply}"
    );
    assert_eq!(spawn_count.load(Ordering::SeqCst), 2);
    let seen = seen_session_files.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0], None);
    assert_eq!(seen[1], Some(PathBuf::from(&orig_file)));
    drop(seen);

    // Verify right-panel Info store reflects Pi's cold-resume latency and original native session ID!
    let pi_card_report = store.process_reclaim_for(HarnessKind::Pi);
    assert!(pi_card_report.last_resume_latency_ms.is_some());
    assert_eq!(
        pi_card_report.last_resumed_session_id.as_deref(),
        Some(orig_sid.as_str())
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r012_pi_stop_turn_then_immediate_submit_ignores_late_old_agent_end() {
    use crate::harness::pi::test_fixture::create_fake_pi_launch_config;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-r012-late-end-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-r012-turn-token");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");
    let pi_dir = dir.join("pi-state");

    let pi_dir_c = pi_dir.clone();
    let ws_c = workspace.clone();
    let factory: PiClientFactory = Arc::new(move |req: &PiSessionLaunchRequest| {
        let (cfg, _) = create_fake_pi_launch_config(
            &pi_dir_c,
            req.cwd.as_deref().unwrap_or(&ws_c),
            req.session_file.as_deref(),
            false,
        );
        PiClient::spawn(&cfg)
    });

    let handle = CoreRuntime::spawn_file_with_factories(
        db_path.clone(),
        CoreRuntimeConfig::default().with_pi_idle_reclaim_timeout(None),
        None,
        Some(factory),
    );
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: workspace.to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    // 1. Start turn 1 (`SLOW_ABORT_LATE_END`) which emits its aborted `agent_end` 120ms AFTER `abort`.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "SLOW_ABORT_LATE_END".into(),
            harness: HarnessKind::Pi,
            model_id: Some("anthropic/claude-sonnet-4".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut thread_id = String::new();
    loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => thread_id = thread.id,
            CoreEvent::StreamTextDelta { thread_id: t, .. } if t == thread_id => break,
            _ => {}
        }
    }

    // 2. StopTurn immediately followed by a brand-new SubmitPrompt BEFORE the stale `agent_end` arrives!
    handle
        .try_send(UiCommand::StopTurn {
            thread_id: thread_id.clone(),
        })
        .unwrap();
    loop {
        if let CoreEvent::TurnStopped { updated_thread, .. } = wait_event(&handle, &mut guard).event
            && updated_thread.id == thread_id
        {
            break;
        }
    }

    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(thread_id.clone()),
            content: "DELAYED_FOLLOWUP 新回合防旧AgentEnd串扰验证".into(),
            harness: HarnessKind::Pi,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    // Wait for the new turn to finish and assert NO premature Idle transition occurred from
    // the stale aborted turn's late `agent_end`, and the new turn's real reply persisted!
    let mut saw_new_turn_running = false;
    let mut saw_premature_idle = false;
    let mut new_turn_reply = String::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state,
                ..
            } if t == thread_id => match state {
                ThreadRunState::Running { .. } => saw_new_turn_running = true,
                ThreadRunState::Idle if saw_new_turn_running => {
                    saw_premature_idle = true;
                }
                ThreadRunState::Completed if saw_new_turn_running => break,
                _ => {}
            },
            CoreEvent::TranscriptItemUpserted {
                thread_id: t,
                item,
            } if t == thread_id => {
                if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                    new_turn_reply = content;
                }
            }
            _ => {}
        }
    }

    assert!(saw_new_turn_running);
    assert!(
        !saw_premature_idle,
        "late AgentEnd from stopped turn 1 must be ignored and must not reset turn 2 to Idle"
    );
    assert!(
        new_turn_reply.contains("新回合防旧AgentEnd串扰验证"),
        "turn 2 must complete cleanly with its own assistant message, got: {new_turn_reply}"
    );

    handle.shutdown();

    // Ensure stale aborted turn text did not leak into SQLite transcript.
    let db = WorkbenchDb::open(&db_path).unwrap();
    let tail = db.load_transcript_tail(&thread_id, 40).unwrap();
    let stale_leaked = tail.items.iter().any(|s| match &s.item {
        TranscriptItem::AssistantMessage { content, .. } => {
            content.contains("旧回合迟到的中止收尾")
        }
        _ => false,
    });
    assert!(!stale_leaked, "stale aborted turn content must not pollute transcript");

    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v3_04_pi_runtime_rejects_unknown_model_without_fallback() {
    use crate::harness::pi::test_fixture::create_fake_pi_launch_config;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-v304-pi-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");
    let pi_dir = dir.join("pi-state");

    let ws_clone = workspace.clone();
    let pi_dir_clone = pi_dir.clone();
    let pi_factory: PiClientFactory = Arc::new(move |req: &PiSessionLaunchRequest| {
        let (cfg, _) = create_fake_pi_launch_config(
            &pi_dir_clone,
            req.cwd.as_deref().unwrap_or(&ws_clone),
            req.session_file.as_deref(),
            false,
        );
        PiClient::spawn(&cfg)
    });

    let handle = CoreRuntime::spawn_file_with_factories(
        db_path,
        CoreRuntimeConfig::default(),
        None,
        Some(pi_factory),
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

    // Submit with an unknown bare model name -> MUST fail explicitly instead of guessing provider.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "invalid bare pi model".into(),
            harness: HarnessKind::Pi,
            model_id: Some("mystery-nonexistent-model".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let err_bare = loop {
        if let CoreEvent::Error { operation, message } = wait_event(&handle, &mut guard).event
            && operation == "PiSubmitPrompt"
        {
            break message;
        }
    };
    assert!(
        err_bare.contains("mystery-nonexistent-model"),
        "expected explicit invalid Pi model error, got: {err_bare}"
    );

    // Submit with an unknown provider/id model name -> MUST also fail against live catalog.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: None,
            content: "invalid provider/id pi model".into(),
            harness: HarnessKind::Pi,
            model_id: Some("openai/nonexistent-v9".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let err_pair = loop {
        if let CoreEvent::Error { operation, message } = wait_event(&handle, &mut guard).event
            && operation == "PiSubmitPrompt"
        {
            break message;
        }
    };
    assert!(
        err_pair.contains("openai/nonexistent-v9"),
        "expected explicit invalid Pi provider/id model error, got: {err_pair}"
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn m4_10_pi_unpersisted_empty_session_cold_resume_preserves_config_without_enoent() {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::AtomicUsize;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-m410-unpersisted-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");
    let phantom_dir = dir.join("phantom-sessions");

    let spawn_seq = Arc::new(AtomicUsize::new(0));
    let seen_session_files = Arc::new(Mutex::new(Vec::<Option<PathBuf>>::new()));
    let cfg_calls = Arc::new(Mutex::new(Vec::<String>::new()));

    let make_unpersisted_factory = |phantom_dir: PathBuf,
                                    spawn_seq: Arc<AtomicUsize>,
                                    seen_files: Arc<Mutex<Vec<Option<PathBuf>>>>,
                                    cfg_calls: Arc<Mutex<Vec<String>>>|
     -> PiClientFactory {
        Arc::new(move |req: &PiSessionLaunchRequest| {
            let idx = spawn_seq.fetch_add(1, Ordering::SeqCst) + 1;
            seen_files.lock().unwrap().push(req.session_file.clone());
            let sid = format!("pi-110-ephemeral-{idx}");
            // Intentionally do NOT create this file on disk, matching Pi 1.10.0 deferred JSONL creation.
            let sfile = phantom_dir
                .join(format!("{sid}.jsonl"))
                .to_string_lossy()
                .into_owned();
            let (c2s_read, c2s_write) = std::io::pipe().unwrap();
            let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
            let cfg_log = Arc::clone(&cfg_calls);

            std::thread::spawn(move || {
                let mut br = BufReader::new(c2s_read);
                let mut line = String::new();
                while br.read_line(&mut line).unwrap_or(0) > 0 {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        line.clear();
                        continue;
                    }
                    let msg: serde_json::Value = serde_json::from_str(trimmed).unwrap();
                    let id = msg.get("id").cloned().unwrap_or(serde_json::Value::Null);
                    let cmd = msg.get("type").and_then(serde_json::Value::as_str).unwrap_or("");
                    let resp = match cmd {
                        "get_state" => serde_json::json!({
                            "type": "response",
                            "id": id,
                            "command": "get_state",
                            "success": true,
                            "data": {
                                "sessionId": sid,
                                "sessionFile": sfile,
                                "isStreaming": false,
                                "thinkingLevel": "medium",
                                "model": { "provider": "anthropic", "id": "claude-sonnet-4" }
                            }
                        }),
                        "get_available_models" => serde_json::json!({
                            "type": "response",
                            "id": id,
                            "command": "get_available_models",
                            "success": true,
                            "data": {
                                "models": [
                                    { "provider": "anthropic", "id": "claude-sonnet-4", "name": "Claude Sonnet 4", "reasoning": true, "input": ["text", "image"] },
                                    { "provider": "openai", "id": "gpt-5.3-codex", "name": "GPT 5.3 Codex", "reasoning": true, "input": ["text", "image"] }
                                ]
                            }
                        }),
                        "get_commands" => serde_json::json!({
                            "type": "response",
                            "id": id,
                            "command": "get_commands",
                            "success": true,
                            "data": { "commands": [] }
                        }),
                        "set_model" => {
                            let p = msg["provider"].as_str().unwrap_or("");
                            let m = msg["modelId"].as_str().unwrap_or("");
                            cfg_log.lock().unwrap().push(format!("set_model:{p}/{m}"));
                            serde_json::json!({
                                "type": "response",
                                "id": id,
                                "command": "set_model",
                                "success": true,
                                "data": {}
                            })
                        }
                        "set_thinking_level" => {
                            let lvl = msg["level"].as_str().unwrap_or("");
                            cfg_log.lock().unwrap().push(format!("set_thinking:{lvl}"));
                            serde_json::json!({
                                "type": "response",
                                "id": id,
                                "command": "set_thinking_level",
                                "success": true,
                                "data": {}
                            })
                        }
                        _ => serde_json::json!({
                            "type": "response",
                            "id": id,
                            "command": cmd,
                            "success": true,
                            "data": {}
                        }),
                    };
                    let _ = writeln!(s2c_write, "{resp}");
                    let _ = s2c_write.flush();
                    line.clear();
                }
            });

            Ok(PiClient::from_io(s2c_read, c2s_write))
        })
    };

    let (ws_id, tid) = {
        let mut db = WorkbenchDb::open(&db_path).unwrap();
        let now = unix_epoch_ms();
        let ws = db
            .open_or_create_project(&workspace.to_string_lossy(), now)
            .unwrap();
        let thr = db
            .create_thread(
                &ws.id,
                "未落盘 Pi 空会话",
                HarnessKind::Pi,
                Some("openai/gpt-5.3-codex"),
                Some(ThinkingLevel::Max),
                None,
                now,
            )
            .unwrap();
        (ws.id, thr.id)
    };

    // 1. First session preparation on Pi 1.10.0 (unpersisted `sessionFile` must NOT be saved to SQLite).
    {
        let handle = CoreRuntime::spawn_file_with_factories(
            db_path.clone(),
            CoreRuntimeConfig::default().with_pi_idle_reclaim_timeout(None),
            None,
            Some(make_unpersisted_factory(
                phantom_dir.clone(),
                Arc::clone(&spawn_seq),
                Arc::clone(&seen_session_files),
                Arc::clone(&cfg_calls),
            )),
        );
        let mut guard = EventSeqGuard::new();
        handle
            .try_send(UiCommand::PreparePiSession {
                thread_id: tid.clone(),
            })
            .unwrap();
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::NativeSessionFileUpdated {
                    thread_id,
                    native_session_file,
                } if thread_id == tid => {
                    assert_eq!(
                        native_session_file, None,
                        "unpersisted sessionFile must not be saved as a disk file"
                    );
                    break;
                }
                CoreEvent::Error { operation, message } => {
                    panic!("unexpected error in {operation}: {message}");
                }
                _ => {}
            }
        }
        handle.shutdown();

        let db = WorkbenchDb::open(&db_path).unwrap();
        assert_eq!(db.get_thread_native_session_file(&tid).unwrap(), None);
    }

    // 2. Cold restart even if SQLite already contains a missing/unpersisted `native_session_file`
    //    path: must NOT fail with `os error 3`, must launch cleanly without `--session`, and must
    //    restore saved model + thinking level.
    {
        let mut db = WorkbenchDb::open(&db_path).unwrap();
        let missing_file = phantom_dir.join("never-written.jsonl");
        db.update_thread_native_session_with_file(
            &tid,
            Some("pi-110-stale-sid"),
            Some(&missing_file.to_string_lossy()),
            unix_epoch_ms(),
        )
        .unwrap();
    }
    cfg_calls.lock().unwrap().clear();

    {
        let handle = CoreRuntime::spawn_file_with_factories(
            db_path.clone(),
            CoreRuntimeConfig::default().with_pi_idle_reclaim_timeout(None),
            None,
            Some(make_unpersisted_factory(
                phantom_dir,
                Arc::clone(&spawn_seq),
                Arc::clone(&seen_session_files),
                Arc::clone(&cfg_calls),
            )),
        );
        let mut guard = EventSeqGuard::new();
        handle
            .try_send(UiCommand::PreparePiSession {
                thread_id: tid.clone(),
            })
            .unwrap();
        let saw_sid;
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::NativeSessionUpdated {
                    thread_id,
                    native_session_id,
                } if thread_id == tid => {
                    saw_sid = native_session_id;
                    break;
                }
                CoreEvent::Error { operation, message } => {
                    panic!("cold resume of unpersisted empty Pi session must not fail ({operation}): {message}");
                }
                _ => {}
            }
        }
        assert_eq!(saw_sid.as_deref(), Some("pi-110-ephemeral-2"));
        // Drain one round-trip via handle.shutdown() after ProcessReclaimUpdated/set_model/set_thinking_level.
        handle
            .try_send(UiCommand::UpdateThreadConfig {
                thread_id: tid.clone(),
                model_id: Some("openai/gpt-5.3-codex".into()),
                thinking_level: Some(ThinkingLevel::Max),
            })
            .unwrap();
        loop {
            if let CoreEvent::ThreadConfigUpdated { thread_id, .. } =
                wait_event(&handle, &mut guard).event
                && thread_id == tid
            {
                break;
            }
        }
        handle.shutdown();
    }

    let _ = ws_id;
    let seen = seen_session_files.lock().unwrap().clone();
    assert_eq!(seen, vec![None, None]);
    let calls = cfg_calls.lock().unwrap().clone();
    assert!(
        calls.iter().any(|c| c == "set_model:openai/gpt-5.3-codex"),
        "expected model restoration after unpersisted empty-session cold start: {calls:?}"
    );
    assert!(
        calls.iter().any(|c| c == "set_thinking:xhigh"),
        "expected thinking restoration after unpersisted empty-session cold start: {calls:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo090_p01_oversized_frame_salvage_and_turn_end_dialog_cleanup() {
    use crate::harness::pi::{MAX_NDJSON_FRAME_BYTES, MAX_PENDING_DIALOG_BYTES};
    use std::io::{BufRead, BufReader, Write};

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo090-p01-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");

    let cancelled_ids = Arc::new(Mutex::new(Vec::<String>::new()));
    let cancelled_log = Arc::clone(&cancelled_ids);
    let pi_factory: PiClientFactory = Arc::new(move |_req: &PiSessionLaunchRequest| {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
        let cancels = Arc::clone(&cancelled_log);

        std::thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let msg: serde_json::Value = serde_json::from_str(trimmed).unwrap();
                let cmd = msg.get("type").and_then(serde_json::Value::as_str).unwrap_or("");
                if cmd == "extension_ui_response" {
                    if msg.get("cancelled").and_then(serde_json::Value::as_bool) == Some(true)
                        && let Some(id) = msg.get("id").and_then(serde_json::Value::as_str)
                    {
                        cancels.lock().unwrap().push(id.to_string());
                    }
                    line.clear();
                    continue;
                }
                let id = msg.get("id").cloned().unwrap_or(serde_json::Value::Null);
                match cmd {
                    "get_state" => {
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "response",
                                "id": id,
                                "command": "get_state",
                                "success": true,
                                "data": {
                                    "sessionId": "pi-wo090-p01",
                                    "isStreaming": false,
                                    "isCompacting": false,
                                    "pendingMessageCount": 0,
                                    "model": { "provider": "anthropic", "id": "claude-sonnet-4", "contextWindow": 200000 }
                                }
                            })
                        );
                    }
                    "get_available_models" => {
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "response",
                                "id": id,
                                "command": "get_available_models",
                                "success": true,
                                "data": {
                                    "models": [{
                                        "provider": "anthropic",
                                        "id": "claude-sonnet-4",
                                        "name": "Claude Sonnet 4",
                                        "reasoning": true,
                                        "contextWindow": 200000
                                    }]
                                }
                            })
                        );
                    }
                    "get_session_stats" => {
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "response",
                                "id": id,
                                "command": "get_session_stats",
                                "success": true,
                                "data": {
                                    "contextUsage": { "tokens": 5000, "contextWindow": 200000, "percent": 2.5 }
                                }
                            })
                        );
                    }
                    "steer" => {
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "response",
                                "id": id,
                                "command": "steer",
                                "success": true,
                                "data": { "disposition": "queued" }
                            })
                        );
                        let _ = writeln!(s2c_write, "{}", serde_json::json!({ "type": "agent_start" }));
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "message_start",
                                "message": { "role": "assistant", "id": "asst-turn3-steered" }
                            })
                        );
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "message_update",
                                "assistantMessageEvent": { "type": "text_delta", "delta": "turn-3-steered-final" }
                            })
                        );
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "message_end",
                                "message": {
                                    "role": "assistant",
                                    "stopReason": "stop",
                                    "content": [{ "type": "text", "text": "turn-3-steered-final" }]
                                }
                            })
                        );
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "agent_end",
                                "messages": [{
                                    "role": "assistant",
                                    "stopReason": "stop",
                                    "content": [{ "type": "text", "text": "turn-3-steered-final" }]
                                }]
                            })
                        );
                    }
                    "prompt" => {
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "response",
                                "id": id,
                                "command": "prompt",
                                "success": true,
                                "data": {}
                            })
                        );
                        let _ = writeln!(s2c_write, "{}", serde_json::json!({ "type": "agent_start" }));
                        // 1. Oversized (>4 MiB) tool_execution_end after normal start
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "tool_execution_start",
                                "toolCallId": "tc-oversized",
                                "toolName": "read",
                                "args": { "path": "huge.log" }
                            })
                        );
                        let huge = "Z".repeat(MAX_NDJSON_FRAME_BYTES + 2048);
                        let _ = write!(
                            s2c_write,
                            "{{\"type\":\"tool_execution_end\",\"toolCallId\":\"tc-oversized\",\"toolName\":\"read\",\"isError\":false,\"result\":\"{huge}\"}}\n"
                        );
                        // 2. Oversized dialog (>512 KiB) must be auto-cancelled immediately + one-shot warning
                        let huge_dlg = "D".repeat(MAX_PENDING_DIALOG_BYTES + 256);
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "extension_ui_request",
                                "id": "dlg-oversized",
                                "method": "confirm",
                                "title": "Huge Dialog",
                                "message": huge_dlg
                            })
                        );
                        // 3. Residual pending dialog left open at turn end must be cancelled on AgentEnd
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "extension_ui_request",
                                "id": "dlg-residual",
                                "method": "confirm",
                                "title": "Residual Dialog",
                                "message": "left open at turn end"
                            })
                        );
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "agent_end",
                                "messages": [{
                                    "role": "assistant",
                                    "stopReason": "stop",
                                    "content": [{ "type": "text", "text": "done" }]
                                }]
                            })
                        );
                    }
                    _ => {
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "response",
                                "id": id,
                                "command": cmd,
                                "success": true,
                                "data": {}
                            })
                        );
                    }
                }
                let _ = s2c_write.flush();
                line.clear();
            }
        });

        Ok(PiClient::from_io(s2c_read, c2s_write))
    });

    let handle = CoreRuntime::spawn_file_with_factories(
        db_path,
        CoreRuntimeConfig::default().with_pi_idle_reclaim_timeout(None),
        None,
        Some(pi_factory),
    );
    let mut guard = EventSeqGuard::new();
    handle
        .try_send(UiCommand::OpenWorkspace {
            path: workspace.to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: None,
            content: "test oversized and dialog cleanup".into(),
            harness: HarnessKind::Pi,
            model_id: Some("anthropic/claude-sonnet-4".into()),
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut saw_tool_succeeded = false;
    let mut saw_oversized_notice = false;
    let mut saw_dialog_limit_notice = false;
    let mut saw_completed = false;

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !saw_completed {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::TranscriptItemUpserted { item, .. }
            | CoreEvent::TranscriptItemAppended { item, .. } => match &item.item {
                TranscriptItem::ToolCall(rec)
                    if rec.id == "tc-oversized" && rec.status == ToolStatus::Succeeded =>
                {
                    saw_tool_succeeded = true;
                }
                TranscriptItem::SystemNotice { content, .. }
                    if content.contains("已截断跳过") =>
                {
                    saw_oversized_notice = true;
                }
                TranscriptItem::SystemNotice { content, .. }
                    if content.contains("扩展对话框超出配额上限") =>
                {
                    saw_dialog_limit_notice = true;
                }
                _ => {}
            },
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } => {
                saw_completed = true;
            }
            _ => {}
        }
    }

    assert!(saw_tool_succeeded, "salvaged oversized tool_execution_end must finish tool as Succeeded");
    assert!(saw_oversized_notice, "content_lost oversized frame must emit clear UI notice");
    assert!(saw_dialog_limit_notice, "oversized dialog must emit one-shot warning notice");
    assert!(saw_completed, "turn must settle cleanly after cancelling residual pending dialog");

    let cancel_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < cancel_deadline && cancelled_ids.lock().unwrap().len() < 2 {
        std::thread::sleep(Duration::from_millis(10));
    }
    let cancels = cancelled_ids.lock().unwrap().clone();
    assert!(
        cancels.contains(&"dlg-oversized".to_string()),
        "oversized dialog must receive cancelled:true, got {cancels:?}"
    );
    assert!(
        cancels.contains(&"dlg-residual".to_string()),
        "residual pending dialog at turn end must receive cancelled:true, got {cancels:?}"
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo090_p02_agent_end_waits_for_get_state_idle_retries_compaction_and_revision_guard() {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo090-p02-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");

    let get_state_calls = Arc::new(AtomicUsize::new(0));
    let get_state_counter = Arc::clone(&get_state_calls);
    let turn3_idle_check_entered = Arc::new(AtomicBool::new(false));
    let turn3_idle_flag = Arc::clone(&turn3_idle_check_entered);
    let pi_factory: PiClientFactory = Arc::new(move |_req: &PiSessionLaunchRequest| {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
        let state_calls = Arc::clone(&get_state_counter);
        let turn3_entered = Arc::clone(&turn3_idle_flag);

        std::thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let mut turn_num = 0usize;
            let mut post_end_state_checks = 0usize;
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let msg: serde_json::Value = serde_json::from_str(trimmed).unwrap();
                let id = msg.get("id").cloned().unwrap_or(serde_json::Value::Null);
                let cmd = msg.get("type").and_then(serde_json::Value::as_str).unwrap_or("");
                match cmd {
                    "get_state" => {
                        state_calls.fetch_add(1, Ordering::SeqCst);
                        let (is_streaming, is_compacting, pending_count) = if turn_num == 1 {
                            post_end_state_checks += 1;
                            if post_end_state_checks == 1 {
                                // First idle check after AgentEnd reports pendingMessageCount=1;
                                // must NOT settle early and must retry after 100ms!
                                (false, false, 1usize)
                            } else {
                                (false, false, 0usize)
                            }
                        } else if turn_num == 2 {
                            post_end_state_checks += 1;
                            if post_end_state_checks == 1 {
                                // First idle check reports compaction still active; send compaction_end shortly after.
                                let _ = writeln!(
                                    s2c_write,
                                    "{}",
                                    serde_json::json!({
                                        "type": "response",
                                        "id": id,
                                        "command": "get_state",
                                        "success": true,
                                        "data": {
                                            "sessionId": "pi-wo090-p02",
                                            "isStreaming": false,
                                            "isCompacting": true,
                                            "pendingMessageCount": 0,
                                            "model": { "provider": "anthropic", "id": "claude-sonnet-4", "contextWindow": 200000 }
                                        }
                                    })
                                );
                                let _ = s2c_write.flush();
                                std::thread::sleep(Duration::from_millis(80));
                                let _ = writeln!(
                                    s2c_write,
                                    "{}",
                                    serde_json::json!({
                                        "type": "auto_compaction_end",
                                        "result": {
                                            "summary": "auto compacted",
                                            "tokensBefore": 90000,
                                            "estimatedTokensAfter": 9500
                                        }
                                    })
                                );
                                let _ = s2c_write.flush();
                                line.clear();
                                continue;
                            } else {
                                (false, false, 0usize)
                            }
                        } else if turn_num == 3 {
                            post_end_state_checks += 1;
                            if post_end_state_checks == 1 {
                                // Simulate a delayed old-turn get_state reply arriving AFTER a new
                                // steer/agent_start superseded the turn revision.
                                turn3_entered.store(true, Ordering::SeqCst);
                                std::thread::sleep(Duration::from_millis(150));
                                (false, false, 0usize)
                            } else {
                                (false, false, 0usize)
                            }
                        } else {
                            (false, false, 0usize)
                        };
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "response",
                                "id": id,
                                "command": "get_state",
                                "success": true,
                                "data": {
                                    "sessionId": "pi-wo090-p02",
                                    "isStreaming": is_streaming,
                                    "isCompacting": is_compacting,
                                    "pendingMessageCount": pending_count,
                                    "model": { "provider": "anthropic", "id": "claude-sonnet-4", "contextWindow": 200000 }
                                }
                            })
                        );
                    }
                    "get_available_models" => {
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "response",
                                "id": id,
                                "command": "get_available_models",
                                "success": true,
                                "data": {
                                    "models": [{
                                        "provider": "anthropic",
                                        "id": "claude-sonnet-4",
                                        "name": "Claude Sonnet 4",
                                        "reasoning": true,
                                        "contextWindow": 200000
                                    }]
                                }
                            })
                        );
                    }
                    "steer" => {
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "response",
                                "id": id,
                                "command": "steer",
                                "success": true,
                                "data": { "disposition": "queued" }
                            })
                        );
                        let _ = writeln!(s2c_write, "{}", serde_json::json!({ "type": "agent_start" }));
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "message_start",
                                "message": { "role": "assistant", "id": "asst-turn3-steered" }
                            })
                        );
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "message_update",
                                "assistantMessageEvent": { "type": "text_delta", "delta": "turn-3-steered-final" }
                            })
                        );
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "message_end",
                                "message": {
                                    "role": "assistant",
                                    "stopReason": "stop",
                                    "content": [{ "type": "text", "text": "turn-3-steered-final" }]
                                }
                            })
                        );
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "agent_end",
                                "messages": [{
                                    "role": "assistant",
                                    "stopReason": "stop",
                                    "content": [{ "type": "text", "text": "turn-3-steered-final" }]
                                }]
                            })
                        );
                    }
                    "prompt" => {
                        turn_num += 1;
                        post_end_state_checks = 0;
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "response",
                                "id": id,
                                "command": "prompt",
                                "success": true,
                                "data": {}
                            })
                        );
                        let _ = writeln!(s2c_write, "{}", serde_json::json!({ "type": "agent_start" }));
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "agent_end",
                                "messages": [{
                                    "role": "assistant",
                                    "stopReason": "stop",
                                    "content": [{ "type": "text", "text": format!("turn-{turn_num}-ok") }]
                                }]
                            })
                        );
                    }
                    _ => {
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "response",
                                "id": id,
                                "command": cmd,
                                "success": true,
                                "data": {}
                            })
                        );
                    }
                }
                let _ = s2c_write.flush();
                line.clear();
            }
        });

        Ok(PiClient::from_io(s2c_read, c2s_write))
    });

    let handle = CoreRuntime::spawn_file_with_factories(
        db_path,
        CoreRuntimeConfig::default().with_pi_idle_reclaim_timeout(None),
        None,
        Some(pi_factory),
    );
    let mut guard = EventSeqGuard::new();
    handle
        .try_send(UiCommand::OpenWorkspace {
            path: workspace.to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    // Turn 1: get_state initially reports pendingMessageCount=1, then retries 100ms later -> idle -> Completed.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "turn 1 pending retry".into(),
            harness: HarnessKind::Pi,
            model_id: Some("anthropic/claude-sonnet-4".into()),
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut thread_id = String::new();
    let deadline1 = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline1 {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => thread_id = thread.id,
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } => break,
            _ => {}
        }
    }
    assert!(!thread_id.is_empty());
    // Startup get_state (1) + first busy get_state (1) + retry idle get_state (1) >= 3.
    assert!(
        get_state_calls.load(Ordering::SeqCst) >= 3,
        "expected retry get_state call after pendingMessageCount=1, count={}",
        get_state_calls.load(Ordering::SeqCst)
    );

    // Turn 2: get_state reports isCompacting=true -> must NOT emit Completed before compaction notice!
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(thread_id.clone()),
            content: "turn 2 wait compaction".into(),
            harness: HarnessKind::Pi,
            model_id: Some("anthropic/claude-sonnet-4".into()),
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut saw_compaction_before_completed = false;
    let mut saw_completed_turn2 = false;
    let deadline2 = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline2 && !saw_completed_turn2 {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::TranscriptItemUpserted { item, .. }
            | CoreEvent::TranscriptItemAppended { item, .. } => {
                if let TranscriptItem::SystemNotice { content, .. } = &item.item
                    && content.contains("上下文压缩完成")
                {
                    assert!(
                        !saw_completed_turn2,
                        "compaction completion must arrive before turn settles as Completed"
                    );
                    saw_compaction_before_completed = true;
                }
            }
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } => {
                assert!(
                    saw_compaction_before_completed,
                    "turn settled as Completed prematurely while Pi was still compacting!"
                );
                saw_completed_turn2 = true;
            }
            _ => {}
        }
    }
    assert!(saw_compaction_before_completed && saw_completed_turn2);

    // Turn 3: stale get_state idle reply from turn 3's first AgentEnd must be ignored once a steer
    // advances the turn revision, settling only after the steered response arrives.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(thread_id.clone()),
            content: "turn 3 revision guard".into(),
            harness: HarnessKind::Pi,
            model_id: Some("anthropic/claude-sonnet-4".into()),
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    // Deterministically wait until turn 3's first get_state idle check is in flight on the server,
    // then inject a steer to bump the turn revision before that stale get_state reply returns.
    let wait_entered = Instant::now() + Duration::from_secs(5);
    while Instant::now() < wait_entered && !turn3_idle_check_entered.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        turn3_idle_check_entered.load(Ordering::SeqCst),
        "turn 3 get_state idle check did not start in time"
    );
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(thread_id),
            content: "steer during settling".into(),
            harness: HarnessKind::Pi,
            model_id: Some("anthropic/claude-sonnet-4".into()),
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut saw_steered_text = false;
    let mut saw_turn3_completed = false;
    let deadline3 = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline3 && !saw_turn3_completed {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::TranscriptItemUpserted { item, .. } => {
                if let TranscriptItem::AssistantMessage { content, .. } = &item.item
                    && content.contains("turn-3-steered-final")
                {
                    saw_steered_text = true;
                }
            }
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } => {
                assert!(
                    saw_steered_text,
                    "stale idle check settled turn 3 before steered output arrived!"
                );
                saw_turn3_completed = true;
            }
            _ => {}
        }
    }
    assert!(saw_steered_text && saw_turn3_completed);

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo090_p03_usage_read_back_on_model_switch_turn_end_compaction_and_zero_guard() {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::AtomicUsize;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo090-p03-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");

    let stats_mode = Arc::new(AtomicUsize::new(0));
    let stats_mode_srv = Arc::clone(&stats_mode);
    let pi_factory: PiClientFactory = Arc::new(move |_req: &PiSessionLaunchRequest| {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
        let mode = Arc::clone(&stats_mode_srv);

        std::thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let mut current_window: u64 = 200_000;
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let msg: serde_json::Value = serde_json::from_str(trimmed).unwrap();
                let id = msg.get("id").cloned().unwrap_or(serde_json::Value::Null);
                let cmd = msg.get("type").and_then(serde_json::Value::as_str).unwrap_or("");
                match cmd {
                    "get_state" => {
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "response",
                                "id": id,
                                "command": "get_state",
                                "success": true,
                                "data": {
                                    "sessionId": "pi-wo090-p03",
                                    "isStreaming": false,
                                    "isCompacting": false,
                                    "pendingMessageCount": 0,
                                    "model": { "provider": "anthropic", "id": "claude-sonnet-4", "contextWindow": current_window }
                                }
                            })
                        );
                    }
                    "get_available_models" => {
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "response",
                                "id": id,
                                "command": "get_available_models",
                                "success": true,
                                "data": {
                                    "models": [
                                        { "provider": "anthropic", "id": "claude-sonnet-4", "name": "Claude Sonnet 4", "reasoning": true, "contextWindow": 200000 },
                                        { "provider": "openai", "id": "gpt-5.3-codex", "name": "GPT 5.3", "reasoning": true, "contextWindow": 128000 }
                                    ]
                                }
                            })
                        );
                    }
                    "set_model" => {
                        let model_id = msg.get("modelId").and_then(serde_json::Value::as_str).unwrap_or("");
                        if model_id == "gpt-5.3-codex" {
                            current_window = 128_000;
                        } else {
                            current_window = 200_000;
                        }
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "response",
                                "id": id,
                                "command": "set_model",
                                "success": true,
                                "data": {
                                    "provider": msg["provider"],
                                    "id": model_id,
                                    "contextWindow": current_window
                                }
                            })
                        );
                    }
                    "get_session_stats" => {
                        let data = match mode.load(Ordering::SeqCst) {
                            // Mode 0: valid measured stats
                            0 => serde_json::json!({
                                "contextUsage": { "tokens": 25000, "contextWindow": current_window, "percent": 12.5 }
                            }),
                            // Mode 1: all-zero unmeasured stats (must NOT overwrite prior 25000!)
                            1 => serde_json::json!({
                                "contextUsage": { "tokens": 0, "contextWindow": 0, "percent": 0 }
                            }),
                            // Mode 2: post-compaction missing `tokens` (must fall back to estimatedTokensAfter!)
                            _ => serde_json::json!({
                                "contextUsage": { "tokens": null, "contextWindow": current_window, "percent": null }
                            }),
                        };
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "response",
                                "id": id,
                                "command": "get_session_stats",
                                "success": true,
                                "data": data
                            })
                        );
                    }
                    "steer" => {
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "response",
                                "id": id,
                                "command": "steer",
                                "success": true,
                                "data": { "disposition": "queued" }
                            })
                        );
                        let _ = writeln!(s2c_write, "{}", serde_json::json!({ "type": "agent_start" }));
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "message_start",
                                "message": { "role": "assistant", "id": "asst-turn3-steered" }
                            })
                        );
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "message_update",
                                "assistantMessageEvent": { "type": "text_delta", "delta": "turn-3-steered-final" }
                            })
                        );
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "message_end",
                                "message": {
                                    "role": "assistant",
                                    "stopReason": "stop",
                                    "content": [{ "type": "text", "text": "turn-3-steered-final" }]
                                }
                            })
                        );
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "agent_end",
                                "messages": [{
                                    "role": "assistant",
                                    "stopReason": "stop",
                                    "content": [{ "type": "text", "text": "turn-3-steered-final" }]
                                }]
                            })
                        );
                    }
                    "prompt" => {
                        let prompt_text = msg.get("message").and_then(serde_json::Value::as_str).unwrap_or("");
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "response",
                                "id": id,
                                "command": "prompt",
                                "success": true,
                                "data": {}
                            })
                        );
                        let _ = writeln!(s2c_write, "{}", serde_json::json!({ "type": "agent_start" }));
                        if prompt_text.contains("ZERO_USAGE") {
                            let _ = writeln!(
                                s2c_write,
                                "{}",
                                serde_json::json!({
                                    "type": "turn_end",
                                    "usage": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 }
                                })
                            );
                        } else if prompt_text.contains("COMPACT_FALLBACK") {
                            let _ = writeln!(s2c_write, "{}", serde_json::json!({ "type": "compaction_start" }));
                            let _ = writeln!(
                                s2c_write,
                                "{}",
                                serde_json::json!({
                                    "type": "compaction_end",
                                    "result": {
                                        "summary": "compacted",
                                        "tokensBefore": 25000,
                                        "estimatedTokensAfter": 6400
                                    }
                                })
                            );
                        } else {
                            let _ = writeln!(s2c_write, "{}", serde_json::json!({ "type": "turn_end" }));
                        }
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "agent_end",
                                "messages": [{
                                    "role": "assistant",
                                    "stopReason": "stop",
                                    "content": [{ "type": "text", "text": "ok" }]
                                }]
                            })
                        );
                    }
                    _ => {
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "response",
                                "id": id,
                                "command": cmd,
                                "success": true,
                                "data": {}
                            })
                        );
                    }
                }
                let _ = s2c_write.flush();
                line.clear();
            }
        });

        Ok(PiClient::from_io(s2c_read, c2s_write))
    });

    let handle = CoreRuntime::spawn_file_with_factories(
        db_path,
        CoreRuntimeConfig::default().with_pi_idle_reclaim_timeout(None),
        None,
        Some(pi_factory),
    );
    let mut guard = EventSeqGuard::new();
    handle
        .try_send(UiCommand::OpenWorkspace {
            path: workspace.to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    // Step 1: Turn 1 records 25000 / 200000 via get_session_stats.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "NORMAL_TURN".into(),
            harness: HarnessKind::Pi,
            model_id: Some("anthropic/claude-sonnet-4".into()),
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut thread_id = String::new();
    let mut latest_usage: Option<crate::model::SessionUsageSnapshot> = None;
    let mut turn1_completed = false;
    let d1 = Instant::now() + Duration::from_secs(10);
    while Instant::now() < d1
        && (!turn1_completed
            || latest_usage
                .as_ref()
                .and_then(|u| u.context_used_tokens)
                != Some(25_000))
    {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => thread_id = thread.id,
            CoreEvent::ThreadUsageUpdated { usage, .. } => latest_usage = Some(usage),
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } => turn1_completed = true,
            _ => {}
        }
    }
    let u1 = latest_usage.expect("turn 1 usage recorded");
    assert_eq!(u1.context_used_tokens, Some(25_000));
    assert_eq!(u1.context_window_tokens, Some(200_000));

    // Step 2: Switch model via UpdateThreadConfig -> get_session_stats refreshes window to 128_000.
    handle
        .try_send(UiCommand::UpdateThreadConfig {
            thread_id: thread_id.clone(),
            model_id: Some("openai/gpt-5.3-codex".into()),
            thinking_level: None,
        })
        .unwrap();
    let mut switched_window = None;
    let d2 = Instant::now() + Duration::from_secs(10);
    while Instant::now() < d2 {
        if let CoreEvent::ThreadUsageUpdated { usage, .. } = wait_event(&handle, &mut guard).event
            && usage.context_window_tokens == Some(128_000)
        {
            switched_window = usage.context_window_tokens;
            break;
        }
    }
    assert_eq!(switched_window, Some(128_000));

    // Step 3: Turn 2 returns all-zero usage -> MUST NOT overwrite prior 25_000 / 128_000!
    stats_mode.store(1, Ordering::SeqCst);
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(thread_id.clone()),
            content: "ZERO_USAGE".into(),
            harness: HarnessKind::Pi,
            model_id: Some("openai/gpt-5.3-codex".into()),
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut zero_guard_usage = None;
    let d3 = Instant::now() + Duration::from_secs(10);
    while Instant::now() < d3 {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadUsageUpdated { usage, .. } => zero_guard_usage = Some(usage),
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } => break,
            _ => {}
        }
    }
    let u3 = zero_guard_usage.expect("turn 2 usage snapshot");
    assert_eq!(
        u3.context_used_tokens,
        Some(25_000),
        "all-zero usage must not overwrite prior valid tokens"
    );
    assert_eq!(
        u3.context_window_tokens,
        Some(128_000),
        "all-zero usage must not overwrite prior valid window"
    );

    // Step 4: Compaction completes while get_session_stats returns tokens:null -> bridges with estimatedTokensAfter=6400!
    stats_mode.store(2, Ordering::SeqCst);
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(thread_id),
            content: "COMPACT_FALLBACK".into(),
            harness: HarnessKind::Pi,
            model_id: Some("openai/gpt-5.3-codex".into()),
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut compacted_usage: Option<crate::model::SessionUsageSnapshot> = None;
    let mut turn4_completed = false;
    let d4 = Instant::now() + Duration::from_secs(10);
    while Instant::now() < d4
        && (!turn4_completed
            || compacted_usage
                .as_ref()
                .and_then(|u| u.context_used_tokens)
                != Some(6_400))
    {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadUsageUpdated { usage, .. } => compacted_usage = Some(usage),
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } => turn4_completed = true,
            _ => {}
        }
    }
    let u4 = compacted_usage.expect("post-compaction usage snapshot");
    assert_eq!(
        u4.context_used_tokens,
        Some(6_400),
        "post-compaction missing tokens must transition using estimatedTokensAfter"
    );
    assert_eq!(u4.context_window_tokens, Some(128_000));
    assert_eq!(u4.context_usage_permille, Some(50)); // 6400 / 128000 = 5.0% = 50 permille

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo090_p04_unknown_or_empty_provider_emits_pi_not_signed_in_error() {
    use crate::harness::pi::PI_NOT_SIGNED_IN_PREFIX;
    use std::io::{BufRead, BufReader, Write};

    for provider_case in ["unknown", ""] {
        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-wo090-p04-{}-{}-{}",
            if provider_case.is_empty() { "empty" } else { provider_case },
            std::process::id(),
            unix_epoch_ms()
        ));
        let workspace = dir.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let db_path = dir.join("workbench.db");

        let provider_owned = provider_case.to_string();
        let pi_factory: PiClientFactory = Arc::new(move |_req: &PiSessionLaunchRequest| {
            let (c2s_read, c2s_write) = std::io::pipe().unwrap();
            let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
            let prov = provider_owned.clone();

            std::thread::spawn(move || {
                let mut br = BufReader::new(c2s_read);
                let mut line = String::new();
                while br.read_line(&mut line).unwrap_or(0) > 0 {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        line.clear();
                        continue;
                    }
                    let msg: serde_json::Value = serde_json::from_str(trimmed).unwrap();
                    let id = msg.get("id").cloned().unwrap_or(serde_json::Value::Null);
                    let cmd = msg.get("type").and_then(serde_json::Value::as_str).unwrap_or("");
                    if cmd == "get_state" {
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "response",
                                "id": id,
                                "command": "get_state",
                                "success": true,
                                "data": {
                                    "sessionId": "pi-not-signed-in-sess",
                                    "isStreaming": false,
                                    "isCompacting": false,
                                    "model": { "provider": prov, "id": "default" }
                                }
                            })
                        );
                        let _ = s2c_write.flush();
                    }
                    line.clear();
                }
            });

            Ok(PiClient::from_io(s2c_read, c2s_write))
        });

        let handle = CoreRuntime::spawn_file_with_factories(
            db_path,
            CoreRuntimeConfig::default().with_pi_idle_reclaim_timeout(None),
            None,
            Some(pi_factory),
        );
        let mut guard = EventSeqGuard::new();
        handle
            .try_send(UiCommand::OpenWorkspace {
                path: workspace.to_string_lossy().into_owned(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, .. } => project.id,
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: None,
                content: "hello pi".into(),
                harness: HarnessKind::Pi,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut saw_not_signed_in_err = false;
        let mut saw_not_signed_in_notice = false;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && (!saw_not_signed_in_err || !saw_not_signed_in_notice) {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::Error { operation, message } if operation == "PiSubmitPrompt" => {
                    assert!(
                        message.starts_with(PI_NOT_SIGNED_IN_PREFIX),
                        "expected {PI_NOT_SIGNED_IN_PREFIX} prefix, got: {message}"
                    );
                    saw_not_signed_in_err = true;
                }
                CoreEvent::TranscriptItemUpserted { item, .. }
                | CoreEvent::TranscriptItemAppended { item, .. } => {
                    if let TranscriptItem::SystemNotice { content, .. } = &item.item
                        && content.contains(PI_NOT_SIGNED_IN_PREFIX)
                    {
                        saw_not_signed_in_notice = true;
                    }
                }
                _ => {}
            }
        }
        assert!(
            saw_not_signed_in_err && saw_not_signed_in_notice,
            "expected [pi-not-signed-in] error and notice for provider={provider_case:?}"
        );

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn wo_093_b6_non_codex_approval_strips_session_approval_note_marker() {
    use std::io::{BufRead, BufReader, Write};

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo093-b6-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");

    let pi_factory: PiClientFactory = Arc::new(move |_req: &PiSessionLaunchRequest| {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
        std::thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let msg: serde_json::Value = serde_json::from_str(trimmed).unwrap();
                let id = msg.get("id").cloned().unwrap_or(serde_json::Value::Null);
                let cmd = msg.get("type").and_then(serde_json::Value::as_str).unwrap_or("");
                match cmd {
                    "get_state" => {
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "response",
                                "id": id,
                                "command": "get_state",
                                "success": true,
                                "data": {
                                    "sessionId": "pi-wo093-b6",
                                    "isStreaming": false,
                                    "isCompacting": false,
                                    "pendingMessageCount": 0,
                                    "model": { "provider": "anthropic", "id": "claude-sonnet-4" }
                                }
                            })
                        );
                    }
                    "prompt" => {
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "response",
                                "id": id,
                                "command": "prompt",
                                "success": true,
                                "data": {}
                            })
                        );
                        let _ = writeln!(s2c_write, "{}", serde_json::json!({ "type": "agent_start" }));
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "extension_ui_request",
                                "id": "dlg-b6-1",
                                "method": "confirm",
                                "title": "Confirm 1",
                                "message": "Approve first action?"
                            })
                        );
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "extension_ui_request",
                                "id": "dlg-b6-2",
                                "method": "confirm",
                                "title": "Confirm 2",
                                "message": "Approve second action?"
                            })
                        );
                    }
                    "extension_ui_response" => {
                        if msg.get("id").and_then(serde_json::Value::as_str) == Some("dlg-b6-2") {
                            let _ = writeln!(
                                s2c_write,
                                "{}",
                                serde_json::json!({
                                    "type": "agent_end",
                                    "messages": [{ "role": "assistant", "stopReason": "stop", "content": [{ "type": "text", "text": "done" }] }]
                                })
                            );
                        }
                    }
                    _ => {
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "response",
                                "id": id,
                                "command": cmd,
                                "success": true,
                                "data": {}
                            })
                        );
                    }
                }
                let _ = s2c_write.flush();
                line.clear();
            }
        });
        Ok(PiClient::from_io(s2c_read, c2s_write))
    });

    let handle = CoreRuntime::spawn_file_with_factories(
        db_path,
        CoreRuntimeConfig::default().with_pi_idle_reclaim_timeout(None),
        None,
        Some(pi_factory),
    );
    let mut guard = EventSeqGuard::new();
    handle
        .try_send(UiCommand::OpenWorkspace {
            path: workspace.to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: None,
            content: "trigger confirm dialogs".into(),
            harness: HarnessKind::Pi,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut thread_id = String::new();
    let mut interaction_ids = Vec::new();
    let dl = Instant::now() + Duration::from_secs(8);
    while Instant::now() < dl && interaction_ids.len() < 2 {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => thread_id = thread.id,
            CoreEvent::InteractionRequested { item, .. } => {
                if let TranscriptItem::Interaction { card, .. } = item.item {
                    interaction_ids.push(card.id);
                }
            }
            _ => {}
        }
    }
    assert_eq!(interaction_ids.len(), 2);

    // 1. Direct ResolveApproval with forged SESSION_APPROVAL_NOTE_MARKER + user note on Pi thread.
    handle
        .try_send(UiCommand::ResolveApproval {
            thread_id: thread_id.clone(),
            interaction_id: interaction_ids[0].clone(),
            approved: true,
            note: Some(InteractionResolution::encode_session_approval_note(Some(
                "keep user note".into(),
            ))),
        })
        .unwrap();
    let dl = Instant::now() + Duration::from_secs(5);
    let mut res1 = None;
    while Instant::now() < dl {
        if let CoreEvent::InteractionResolved {
            interaction_id,
            resolution,
            ..
        } = wait_event(&handle, &mut guard).event
            && interaction_id == interaction_ids[0]
        {
            res1 = Some(resolution);
            break;
        }
    }
    let res1 = res1.expect("first approval resolved");
    assert!(
        !res1.is_approved_for_session(),
        "non-Codex thread must strip SESSION_APPROVAL_NOTE_MARKER"
    );
    assert_eq!(
        res1,
        InteractionResolution::Approved {
            note: Some("keep user note".to_string())
        }
    );

    // 2. ResolveApprovalForSession on Pi thread also strips marker -> plain single approval.
    handle
        .try_send(UiCommand::ResolveApprovalForSession {
            thread_id,
            interaction_id: interaction_ids[1].clone(),
            note: None,
        })
        .unwrap();
    let dl = Instant::now() + Duration::from_secs(5);
    let mut res2 = None;
    while Instant::now() < dl {
        if let CoreEvent::InteractionResolved {
            interaction_id,
            resolution,
            ..
        } = wait_event(&handle, &mut guard).event
            && interaction_id == interaction_ids[1]
        {
            res2 = Some(resolution);
            break;
        }
    }
    let res2 = res2.expect("second approval resolved");
    assert!(!res2.is_approved_for_session());
    assert_eq!(res2, InteractionResolution::Approved { note: None });

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo_093_b7_pi_async_session_stats_never_blocks_core_worker_loop() {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::AtomicBool;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo093-b7-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");

    let reply_stats = Arc::new(AtomicBool::new(false));
    let reply_stats_srv = Arc::clone(&reply_stats);
    let pi_factory: PiClientFactory = Arc::new(move |_req: &PiSessionLaunchRequest| {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
        let should_reply = Arc::clone(&reply_stats_srv);
        std::thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let msg: serde_json::Value = serde_json::from_str(trimmed).unwrap();
                let id = msg.get("id").cloned().unwrap_or(serde_json::Value::Null);
                let cmd = msg.get("type").and_then(serde_json::Value::as_str).unwrap_or("");
                match cmd {
                    "get_state" => {
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "response",
                                "id": id,
                                "command": "get_state",
                                "success": true,
                                "data": {
                                    "sessionId": "pi-wo093-b7",
                                    "isStreaming": false,
                                    "isCompacting": false,
                                    "pendingMessageCount": 0,
                                    "model": { "provider": "anthropic", "id": "claude-sonnet-4", "contextWindow": 200000 }
                                }
                            })
                        );
                    }
                    "get_session_stats" => {
                        // When `should_reply` is false, deliberately drop the response so a
                        // synchronous 30s RPC call would stall the CoreWorker main loop!
                        if should_reply.load(Ordering::SeqCst) {
                            let _ = writeln!(
                                s2c_write,
                                "{}",
                                serde_json::json!({
                                    "type": "response",
                                    "id": id,
                                    "command": "get_session_stats",
                                    "success": true,
                                    "data": {
                                        "contextUsage": { "tokens": 42000, "contextWindow": 200000, "percent": 21 }
                                    }
                                })
                            );
                        }
                    }
                    "prompt" => {
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "response",
                                "id": id,
                                "command": "prompt",
                                "success": true,
                                "data": {}
                            })
                        );
                        let _ = writeln!(s2c_write, "{}", serde_json::json!({ "type": "agent_start" }));
                        let _ = writeln!(s2c_write, "{}", serde_json::json!({ "type": "turn_end" }));
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "agent_end",
                                "messages": [{ "role": "assistant", "stopReason": "stop", "content": [{ "type": "text", "text": "ok" }] }]
                            })
                        );
                    }
                    _ => {
                        let _ = writeln!(
                            s2c_write,
                            "{}",
                            serde_json::json!({
                                "type": "response",
                                "id": id,
                                "command": cmd,
                                "success": true,
                                "data": {}
                            })
                        );
                    }
                }
                let _ = s2c_write.flush();
                line.clear();
            }
        });
        Ok(PiClient::from_io(s2c_read, c2s_write))
    });

    let handle = CoreRuntime::spawn_file_with_factories(
        db_path,
        CoreRuntimeConfig::default().with_pi_idle_reclaim_timeout(None),
        None,
        Some(pi_factory),
    );
    let mut guard = EventSeqGuard::new();
    handle
        .try_send(UiCommand::OpenWorkspace {
            path: workspace.to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    // Turn 1: get_session_stats hangs, yet CoreWorker completes the turn and serves UI commands
    // immediately (< 2s) without blocking on the 3s/30s RPC timeout.
    let t0 = Instant::now();
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "turn-with-hung-stats".into(),
            harness: HarnessKind::Pi,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut thread_id = String::new();
    let dl = Instant::now() + Duration::from_secs(2);
    let mut completed = false;
    while Instant::now() < dl {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => thread_id = thread.id,
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } => {
                completed = true;
                break;
            }
            _ => {}
        }
    }
    assert!(completed, "turn must complete without waiting on hung get_session_stats");
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "CoreWorker main loop must not block on get_session_stats"
    );

    // CoreWorker remains immediately responsive while background get_session_stats is still hung.
    let probe_start = Instant::now();
    handle
        .try_send(UiCommand::CreateThread {
            workspace_id: ws_id.clone(),
            title: "Responsiveness Probe".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    let probe_dl = Instant::now() + Duration::from_secs(2);
    let mut probe_ok = false;
    while Instant::now() < probe_dl {
        if matches!(
            wait_event(&handle, &mut guard).event,
            CoreEvent::ThreadCreated { .. }
        ) {
            probe_ok = true;
            break;
        }
    }
    assert!(probe_ok && probe_start.elapsed() < Duration::from_secs(1));

    // Turn 2: enable get_session_stats replies and verify async SessionStatsResolved updates usage.
    reply_stats.store(true, Ordering::SeqCst);
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(thread_id),
            content: "turn-with-live-stats".into(),
            harness: HarnessKind::Pi,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut saw_async_usage = false;
    let dl = Instant::now() + Duration::from_secs(8);
    while Instant::now() < dl {
        if let CoreEvent::ThreadUsageUpdated { usage, .. } = wait_event(&handle, &mut guard).event
            && usage.context_used_tokens == Some(42_000)
            && usage.context_window_tokens == Some(200_000)
        {
            saw_async_usage = true;
            break;
        }
    }
    assert!(saw_async_usage, "expected async SessionStatsResolved usage update");

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
