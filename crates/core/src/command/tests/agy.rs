use super::super::*;
use super::wait_event;
use crate::model::{InteractionResolution, WorkbenchStore};

#[test]
fn m3_01_agy_acp_full_projection_steer_mode_config_and_session_load_cold_resume() {
    use crate::harness::agy::test_fixture::create_fake_agy_launch_config;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-m3-01-agy-e2e-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-agy-m3-01");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");
    let agy_dir = dir.join("agy-state");
    let (_, log_path) = create_fake_agy_launch_config(&agy_dir, &workspace, true);

    let spawned_jobs: Arc<Mutex<Vec<Arc<crate::process::ProcessJob>>>> =
        Arc::new(Mutex::new(Vec::new()));
    let make_agy_factory = |agy_dir: PathBuf,
                            workspace: PathBuf,
                            jobs: Arc<Mutex<Vec<Arc<crate::process::ProcessJob>>>>|
     -> AgyClientFactory {
        Arc::new(move |req: &AgySessionLaunchRequest| {
            let (cfg, _) = create_fake_agy_launch_config(
                &agy_dir,
                req.cwd.as_deref().unwrap_or(&workspace),
                true,
            );
            let client = AgyClient::spawn(&cfg)?;
            if let Some(job) = client.job() {
                jobs.lock().unwrap().push(job);
            }
            Ok(client)
        })
    };

    // Session 1: full projection, mode switch, config option update, mid-turn concurrent steer.
    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        None,
        None,
        Some(make_agy_factory(
            agy_dir.clone(),
            workspace.clone(),
            Arc::clone(&spawned_jobs),
        )),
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
            content: "FULL_PROJECTION".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-4-hydrogen".into()),
            thinking_level: Some(ThinkingLevel::Max),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut thread_id = String::new();
    let mut native_sid = String::new();
    let mut saw_models = false;
    let mut saw_levels = false;
    let mut saw_title = None;
    let mut saw_mode = None;
    let mut saw_reasoning_delta = String::new();
    let mut saw_text_delta = String::new();
    let mut saw_confirmed_diff = Vec::new();
    let mut saw_usage_metrics = TurnMetrics::empty();

    let deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < deadline {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => {
                assert_eq!(thread.harness, HarnessKind::Agy);
                thread_id = thread.id;
            }
            CoreEvent::NativeSessionUpdated {
                thread_id: t,
                native_session_id: Some(sid),
            } if t == thread_id => {
                native_sid = sid;
            }
            CoreEvent::ModelsLoaded {
                harness: HarnessKind::Agy,
                models,
            } => {
                if models.iter().any(|m| m.id == "gemini-4-neon")
                    && models.iter().any(|m| m.id == "gemini-4-hydrogen")
                {
                    saw_models = true;
                }
            }
            CoreEvent::ThinkingLevelsLoaded {
                harness: HarnessKind::Agy,
                levels,
            } => {
                if levels.contains(&ThinkingLevel::High) && levels.contains(&ThinkingLevel::Max)
                {
                    saw_levels = true;
                }
            }
            CoreEvent::ThreadTitleUpdated {
                thread_id: t,
                title,
            } if t == thread_id => {
                saw_title = Some(title);
            }
            CoreEvent::SessionModeUpdated {
                thread_id: t,
                mode_id,
            } if t == thread_id => {
                saw_mode = Some(mode_id);
            }
            CoreEvent::ReasoningDelta {
                thread_id: t,
                delta,
                ..
            } if t == thread_id => {
                saw_reasoning_delta.push_str(&delta);
            }
            CoreEvent::StreamTextDelta {
                thread_id: t,
                delta,
                ..
            } if t == thread_id => {
                saw_text_delta.push_str(&delta);
            }
            CoreEvent::TurnChangesUpdated {
                thread_id: t,
                changes,
            } if t == thread_id => {
                saw_confirmed_diff = changes;
            }
            CoreEvent::TurnMetricsUpdated {
                thread_id: t,
                turn_metrics,
            } if t == thread_id => {
                if turn_metrics.context_used_tokens.is_some() {
                    saw_usage_metrics = turn_metrics;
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

    assert!(!thread_id.is_empty());
    assert!(native_sid.starts_with("agy-sess-"), "got {native_sid}");
    assert!(saw_models, "agy model catalog must be projected");
    assert!(saw_levels, "agy thought_level options must be projected");
    assert_eq!(saw_title.as_deref(), Some("ACP 投影验证会话"));
    assert_eq!(saw_mode.as_deref(), Some("plan"));
    assert!(saw_reasoning_delta.contains("Step 1: inspect files."));
    assert!(
        saw_text_delta.contains("Hello from agy (gemini-4-hydrogen/xhigh)!"),
        "got text: {saw_text_delta}"
    );
    assert_eq!(saw_confirmed_diff.len(), 1);
    assert_eq!(saw_confirmed_diff[0].path, "src/main.rs");
    assert!(saw_confirmed_diff[0].confirmed);
    assert_eq!(saw_usage_metrics.context_used_tokens, Some(12800));
    assert_eq!(saw_usage_metrics.context_window_tokens, Some(1_000_000));

    // Switch session mode via `session/set_mode` and config via `UpdateThreadConfig`.
    handle
        .try_send(UiCommand::SetAgySessionMode {
            thread_id: thread_id.clone(),
            mode_id: "auto".into(),
        })
        .unwrap();
    let mut switched_auto = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !switched_auto {
        if let CoreEvent::SessionModeUpdated {
            thread_id: t,
            mode_id,
        } = wait_event(&handle, &mut guard).event
            && t == thread_id
            && mode_id == "auto"
        {
            switched_auto = true;
        }
    }
    assert!(switched_auto, "session/set_mode must emit SessionModeUpdated");

    handle
        .try_send(UiCommand::UpdateThreadConfig {
            thread_id: thread_id.clone(),
            model_id: Some("gemini-4-neon".into()),
            thinking_level: Some(ThinkingLevel::High),
        })
        .unwrap();
    loop {
        if let CoreEvent::ThreadConfigUpdated {
            thread_id: t,
            model_id,
            ..
        } = wait_event(&handle, &mut guard).event
            && t == thread_id
            && model_id.as_deref() == Some("gemini-4-neon")
        {
            break;
        }
    }

    // Mid-turn concurrent steering (`WAIT_FOR_STEER` + `STEER:focus-now`).
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(thread_id.clone()),
            content: "WAIT_FOR_STEER".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_initial_partial = false;
    while Instant::now() < deadline && !saw_initial_partial {
        if let CoreEvent::StreamTextDelta {
            thread_id: t,
            delta,
            ..
        } = wait_event(&handle, &mut guard).event
            && t == thread_id
            && delta.contains("Initial partial")
        {
            saw_initial_partial = true;
        }
    }
    assert!(saw_initial_partial);

    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(thread_id.clone()),
            content: "STEER:focus-now".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut steered_reply = String::new();
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::TranscriptItemUpserted {
                thread_id: t,
                item,
            } if t == thread_id => {
                if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                    steered_reply = content;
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
        steered_reply.contains("[steered:focus-now]"),
        "concurrent steer must complete in-flight turn, got: {steered_reply}"
    );

    handle.shutdown();

    // Verify Job Object 1 drained completely to zero surviving PIDs (including grandchild).
    {
        let jobs = spawned_jobs.lock().unwrap();
        assert_eq!(jobs.len(), 1);
        assert!(
            jobs[0].alive_pids().unwrap().is_empty(),
            "first agy Job Object must have 0 survivors after shutdown"
        );
    }

    // Session 2: cold restart on the same SQLite DB -> `session/load` with original native_sid.
    let handle2 = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        None,
        None,
        Some(make_agy_factory(
            agy_dir.clone(),
            workspace.clone(),
            Arc::clone(&spawned_jobs),
        )),
    );
    let mut guard2 = EventSeqGuard::new();
    handle2
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(thread_id.clone()),
            content: "冷续原会话校验".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut resumed_reply = String::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        match wait_event(&handle2, &mut guard2).event {
            CoreEvent::TranscriptItemUpserted {
                thread_id: t,
                item,
            } if t == thread_id => {
                if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                    resumed_reply = content;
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
        resumed_reply.contains(&format!("AGY_ECHO({native_sid}): 冷续原会话校验")),
        "cold resume must load exact original native_session_id, got: {resumed_reply}"
    );

    handle2.shutdown();
    {
        let jobs = spawned_jobs.lock().unwrap();
        assert_eq!(jobs.len(), 2);
        assert!(jobs[1].alive_pids().unwrap().is_empty());
    }

    // Verify wire log recorded `session/new` once and `session/load` once with original sid.
    let wire_log = std::fs::read_to_string(&log_path).expect("read agy wire log");
    let new_count = wire_log
        .lines()
        .filter(|l| l.contains("\"method\":\"session/new\""))
        .count();
    let load_count = wire_log
        .lines()
        .filter(|l| l.contains("\"method\":\"session/load\"") && l.contains(&native_sid))
        .count();
    assert_eq!(new_count, 1, "session/new should run only on initial turn");
    assert_eq!(
        load_count, 1,
        "cold restart must call session/load with original native_session_id"
    );

    // Verify SQLite persisted title, no duplicated `[replayed history]`, and all distinct items.
    let db = WorkbenchDb::open(&db_path).unwrap();
    let meta = db
        .get_thread_metadata(&thread_id, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta.title, "ACP 投影验证会话");
    assert_eq!(meta.native_session_id.as_deref(), Some(native_sid.as_str()));
    let tail = db.load_transcript_tail(&thread_id, 60).unwrap();
    let leaked_replay = tail.items.iter().any(|s| match &s.item {
        TranscriptItem::AssistantMessage { content, .. } => {
            content.contains("[replayed history]")
        }
        _ => false,
    });
    assert!(
        !leaked_replay,
        "session/load history replay must be drained and never duplicated in SQLite"
    );

    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn m3_02_agy_permission_elicitation_single_reply_unknown_32601_and_reused_peer_id_cold_restart()
{
    use crate::harness::agy::test_fixture::create_fake_agy_launch_config;
    use crate::model::InteractionPayload;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-m3-02-agy-bidir-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-agy-m3-02");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");
    let agy_dir = dir.join("agy-state");
    let (_, log_path) = create_fake_agy_launch_config(&agy_dir, &workspace, false);

    let make_agy_factory = |agy_dir: PathBuf, workspace: PathBuf| -> AgyClientFactory {
        Arc::new(move |req: &AgySessionLaunchRequest| {
            let (cfg, _) = create_fake_agy_launch_config(
                &agy_dir,
                req.cwd.as_deref().unwrap_or(&workspace),
                false,
            );
            AgyClient::spawn(&cfg)
        })
    };

    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        None,
        None,
        Some(make_agy_factory(agy_dir.clone(), workspace.clone())),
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
            content: "PERMISSION_AND_ELICIT_AND_UNKNOWN".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut thread_id = String::new();
    let mut saw_unknown_notice = false;
    let mut first_perm_interaction_id = String::new();
    let mut resolved_interactions = 0usize;
    let mut final_reply = String::new();

    let deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < deadline {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => thread_id = thread.id,
            CoreEvent::TranscriptItemAppended {
                thread_id: t,
                item,
            } if t == thread_id => {
                if let TranscriptItem::SystemNotice { content, .. } = item.item
                    && content.contains("custom/unsupported_probe")
                    && content.contains("-32601")
                {
                    saw_unknown_notice = true;
                }
            }
            CoreEvent::InteractionRequested {
                updated_thread,
                item,
            } if updated_thread.id == thread_id => {
                assert_eq!(updated_thread.state, ThreadRunState::NeedsAttention);
                assert_eq!(updated_thread.pending_interactions.len(), 1);
                if let TranscriptItem::Interaction { card, .. } = item.item {
                    assert!(
                        card.id.starts_with("agy-ui-"),
                        "interaction_id must use globally unique agy-ui prefix, got {}",
                        card.id
                    );
                    match card.payload {
                        InteractionPayload::Approval(ref detail) => {
                            assert_eq!(detail.command.as_deref(), Some("cargo check"));
                            assert!(
                                detail
                                    .reason
                                    .as_deref()
                                    .unwrap_or("")
                                    .contains("Allow session (allow_session)"),
                                "permission card must preserve advertised options"
                            );
                            first_perm_interaction_id = card.id.clone();
                            // Intentionally send DUPLICATE approval commands to prove atomic single reply!
                            handle
                                .try_send(UiCommand::ResolveApproval {
                                    thread_id: thread_id.clone(),
                                    interaction_id: card.id.clone(),
                                    approved: true,
                                    note: None,
                                })
                                .unwrap();
                            handle
                                .try_send(UiCommand::ResolveApproval {
                                    thread_id: thread_id.clone(),
                                    interaction_id: card.id,
                                    approved: true,
                                    note: None,
                                })
                                .unwrap();
                        }
                        InteractionPayload::Question(ref detail) => {
                            if detail.multi_select {
                                handle
                                    .try_send(UiCommand::ResolveQuestion {
                                        thread_id: thread_id.clone(),
                                        interaction_id: card.id,
                                        selected_options: vec![
                                            "opt-0".into(),
                                            "opt-1".into(),
                                        ],
                                        free_text: None,
                                    })
                                    .unwrap();
                            } else if !detail.options.is_empty() {
                                handle
                                    .try_send(UiCommand::ResolveQuestion {
                                        thread_id: thread_id.clone(),
                                        interaction_id: card.id,
                                        selected_options: vec!["opt-1".into()],
                                        free_text: Some("custom-note".into()),
                                    })
                                    .unwrap();
                            } else {
                                handle
                                    .try_send(UiCommand::ResolveQuestion {
                                        thread_id: thread_id.clone(),
                                        interaction_id: card.id,
                                        selected_options: Vec::new(),
                                        free_text: Some("v1.5.30".into()),
                                    })
                                    .unwrap();
                            }
                        }
                    }
                }
            }
            CoreEvent::InteractionResolved { updated_thread, .. }
                if updated_thread.id == thread_id =>
            {
                resolved_interactions += 1;
                assert_eq!(updated_thread.pending_interactions.len(), 0);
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
            } if t == thread_id => break,
            _ => {}
        }
    }

    assert!(saw_unknown_notice, "unknown ACP request must leave transcript notice");
    assert_eq!(
        resolved_interactions, 4,
        "permission + 3 elicitations must each resolve strictly once"
    );
    assert!(final_reply.contains("\"unknownCode\":-32601"), "got: {final_reply}");
    assert!(final_reply.contains("\"optionId\":\"allow-once\""), "got: {final_reply}");
    assert!(final_reply.contains("\"profile\":\"release\""), "got: {final_reply}");
    assert!(
        final_reply.contains("\"profile_other\":\"custom-note\""),
        "got: {final_reply}"
    );
    assert!(
        final_reply.contains("\"features\":[\"telemetry\",\"cache\"]"),
        "got: {final_reply}"
    );
    assert!(final_reply.contains("\"tag\":\"v1.5.30\""), "got: {final_reply}");

    // Verify wire log proves duplicate ResolveApproval produced strictly 1 reply for peer id 101!
    let wire_log = std::fs::read_to_string(&log_path).expect("read wire log");
    let id_101_replies: Vec<&str> = wire_log
        .lines()
        .filter(|l| l.contains("\"event\":\"client_reply_count\"") && l.contains("\"id\":101"))
        .collect();
    assert_eq!(
        id_101_replies.len(),
        1,
        "peer request id 101 must receive strictly ONE wire reply despite duplicate clicks: {id_101_replies:?}"
    );
    assert!(id_101_replies[0].contains("\"count\":1"));

    handle.shutdown();

    // Cold restart on SAME SQLite DB and trigger `REUSED_PEER_ID_PERM` (reuses peer request id 101 & toolCallId call-1!).
    let handle2 = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        None,
        None,
        Some(make_agy_factory(agy_dir, workspace)),
    );
    let mut guard2 = EventSeqGuard::new();
    handle2
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(thread_id.clone()),
            content: "REUSED_PEER_ID_PERM".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut second_perm_interaction_id = String::new();
    let mut reused_reply = String::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        match wait_event(&handle2, &mut guard2).event {
            CoreEvent::InteractionRequested {
                updated_thread,
                item,
            } if updated_thread.id == thread_id => {
                if let TranscriptItem::Interaction { card, .. } = item.item {
                    second_perm_interaction_id = card.id.clone();
                    handle2
                        .try_send(UiCommand::ResolveApproval {
                            thread_id: thread_id.clone(),
                            interaction_id: card.id,
                            approved: false,
                            note: Some("deny on restart".into()),
                        })
                        .unwrap();
                }
            }
            CoreEvent::TranscriptItemUpserted {
                thread_id: t,
                item,
            } if t == thread_id => {
                if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                    reused_reply = content;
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

    assert!(!second_perm_interaction_id.is_empty());
    assert_ne!(
        first_perm_interaction_id, second_perm_interaction_id,
        "cold restart with reused peer request ID 101 must allocate a distinct global interaction_id"
    );
    assert!(
        reused_reply.contains("\"optionId\":\"reject-once\""),
        "rejected permission must write back reject_once optionId, got: {reused_reply}"
    );

    handle2.shutdown();

    // Verify ALL 5 interaction cards coexist cleanly in SQLite without UNIQUE conflicts.
    let db = WorkbenchDb::open(&db_path).unwrap();
    let tail = db.load_transcript_tail(&thread_id, 60).unwrap();
    let interaction_ids: Vec<&str> = tail
        .items
        .iter()
        .filter_map(|s| match &s.item {
            TranscriptItem::Interaction { card, .. } => Some(card.id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(interaction_ids.len(), 5, "all 5 interaction cards must survive cold restart");
    assert!(interaction_ids.contains(&first_perm_interaction_id.as_str()));
    assert!(interaction_ids.contains(&second_perm_interaction_id.as_str()));

    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn m3_02_agy_stop_turn_and_crash_auto_settle_pending_ui_with_codex_pi_agy_coexistence() {
    use crate::harness::agy::test_fixture::create_fake_agy_launch_config;
    use crate::harness::pi::test_fixture::create_fake_pi_launch_config;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-m3-coexist-settle-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-three-harness");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");
    let pi_dir = dir.join("pi-state");
    let agy_dir = dir.join("agy-state");
    let (_, agy_log_path) = create_fake_agy_launch_config(&agy_dir, &workspace, false);

    // Codex mock factory (in-memory std::io::pipe)
    let codex_factory: CodexClientFactory = Arc::new(move || {
        use std::io::{BufRead as _, BufReader, Write as _};
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        thread::spawn(move || {
            let mut reader = BufReader::new(c2s_read);
            let mut writer = s2c_write;
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let v: serde_json::Value = match serde_json::from_str(line.trim()) {
                    Ok(v) => v,
                    Err(_) => {
                        line.clear();
                        continue;
                    }
                };
                let id = v.get("id").cloned();
                let method = v.get("method").and_then(|m| m.as_str()).unwrap_or("");
                match method {
                    "initialize" => {
                        let resp = serde_json::json!({"id": id, "result": {"userAgent": "codex-mock"}});
                        let _ = writeln!(writer, "{resp}");
                    }
                    "thread/start" => {
                        let resp = serde_json::json!({"id": id, "result": {"thread": {"id": "codex-coexist-1"}}});
                        let _ = writeln!(writer, "{resp}");
                    }
                    "turn/start" => {
                        let resp = serde_json::json!({"id": id, "result": {"turn": {"id": "turn-c1", "status": "inProgress"}}});
                        let _ = writeln!(writer, "{resp}");
                        let _ = writeln!(
                            writer,
                            "{}",
                            serde_json::json!({"method": "turn/started", "params": {"threadId": "codex-coexist-1", "turn": {"id": "turn-c1"}}})
                        );
                        let _ = writeln!(
                            writer,
                            "{}",
                            serde_json::json!({
                                "method": "item/completed",
                                "params": {
                                    "threadId": "codex-coexist-1",
                                    "turnId": "turn-c1",
                                    "item": {"id": "msg-c1", "type": "agentMessage", "text": "CODEX_COEXIST_OK"}
                                }
                            })
                        );
                        let _ = writeln!(
                            writer,
                            "{}",
                            serde_json::json!({"method": "turn/completed", "params": {"threadId": "codex-coexist-1", "turn": {"id": "turn-c1", "status": "completed"}}})
                        );
                    }
                    _ => {}
                }
                let _ = writer.flush();
                line.clear();
            }
        });
        Ok(CodexClient::from_io(s2c_read, c2s_write, None))
    });

    let pi_dir_c = pi_dir.clone();
    let ws_pi = workspace.clone();
    let pi_factory: PiClientFactory = Arc::new(move |req: &PiSessionLaunchRequest| {
        let (cfg, _) = create_fake_pi_launch_config(
            &pi_dir_c,
            req.cwd.as_deref().unwrap_or(&ws_pi),
            req.session_file.as_deref(),
            false,
        );
        PiClient::spawn(&cfg)
    });

    let agy_dir_c = agy_dir.clone();
    let ws_agy = workspace.clone();
    let agy_factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let (cfg, _) = create_fake_agy_launch_config(
            &agy_dir_c,
            req.cwd.as_deref().unwrap_or(&ws_agy),
            false,
        );
        AgyClient::spawn(&cfg)
    });

    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default().with_pi_idle_reclaim_timeout(None),
        Some(codex_factory),
        Some(pi_factory),
        Some(agy_factory),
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

    // 1. Verify Codex + Pi + agy coexistence in one runtime & store!
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "codex ping".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut codex_tid = String::new();
    loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } if thread.harness == HarnessKind::Codex => {
                codex_tid = thread.id;
            }
            CoreEvent::ThreadStateUpdated {
                thread_id,
                state: ThreadRunState::Completed,
                ..
            } if thread_id == codex_tid => break,
            _ => {}
        }
    }

    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "pi ping".into(),
            harness: HarnessKind::Pi,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut pi_tid = String::new();
    loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } if thread.harness == HarnessKind::Pi => {
                pi_tid = thread.id;
            }
            CoreEvent::ThreadStateUpdated {
                thread_id,
                state: ThreadRunState::Completed,
                ..
            } if thread_id == pi_tid => break,
            _ => {}
        }
    }

    // Verify store switches cleanly between all 3 Harnesses and exposes each Harness's model scope.
    store.set_new_thread_harness(HarnessKind::Agy);
    assert_eq!(store.active_harness(), HarnessKind::Agy);
    assert!(
        store
            .active_available_models()
            .iter()
            .all(|m| m.harness == HarnessKind::Agy)
    );
    store.set_new_thread_harness(HarnessKind::Pi);
    assert_eq!(store.active_harness(), HarnessKind::Pi);
    store.set_new_thread_harness(HarnessKind::Codex);
    assert_eq!(store.active_harness(), HarnessKind::Codex);

    // 2. agy `HOLD_PENDING_FOR_CANCEL` -> `StopTurn` must send `session/cancel`, settle card,
    //    zero inbox count, and allow an immediate follow-up turn to complete cleanly.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "HOLD_PENDING_FOR_CANCEL".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut agy_tid = String::new();
    loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } if thread.harness == HarnessKind::Agy => {
                agy_tid = thread.id;
            }
            CoreEvent::InteractionRequested { updated_thread, .. }
                if updated_thread.id == agy_tid =>
            {
                assert_eq!(updated_thread.pending_interactions.len(), 1);
                break;
            }
            _ => {}
        }
    }

    handle
        .try_send(UiCommand::StopTurn {
            thread_id: agy_tid.clone(),
        })
        .unwrap();
    let mut saw_settled_on_stop = false;
    let mut saw_turn_stopped = false;
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline && !(saw_settled_on_stop && saw_turn_stopped) {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::InteractionResolved {
                updated_thread,
                resolution,
                ..
            } if updated_thread.id == agy_tid => {
                assert!(matches!(resolution, InteractionResolution::Settled { .. }));
                assert_eq!(updated_thread.pending_interactions.len(), 0);
                saw_settled_on_stop = true;
            }
            CoreEvent::TurnStopped { updated_thread, .. } if updated_thread.id == agy_tid => {
                assert_eq!(updated_thread.state, ThreadRunState::Idle);
                assert_eq!(updated_thread.pending_interactions.len(), 0);
                saw_turn_stopped = true;
            }
            _ => {}
        }
    }
    assert!(saw_settled_on_stop && saw_turn_stopped);

    // Follow-up turn on the same agy thread after StopTurn must succeed cleanly!
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(agy_tid.clone()),
            content: "取消后新回合验证".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut followup_reply = String::new();
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::TranscriptItemUpserted {
                thread_id: t,
                item,
            } if t == agy_tid => {
                if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                    followup_reply = content;
                }
            }
            CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state: ThreadRunState::Completed,
                ..
            } if t == agy_tid => break,
            _ => {}
        }
    }
    assert!(
        followup_reply.contains("取消后新回合验证"),
        "follow-up turn after StopTurn must succeed, got: {followup_reply}"
    );

    // 3. agy `CRASH_WHILE_PENDING` -> unexpected process exit must auto-settle pending
    //    permission card, zero inbox count, write audit notice, and leave Codex & Pi untouched!
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(agy_tid.clone()),
            content: "CRASH_WHILE_PENDING".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut saw_crash_pending = false;
    let mut saw_crash_settled = false;
    let mut saw_crash_notice = false;
    let mut saw_crash_idle = false;
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline
        && !(saw_crash_pending && saw_crash_settled && saw_crash_notice && saw_crash_idle)
    {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::InteractionRequested { updated_thread, .. }
                if updated_thread.id == agy_tid =>
            {
                assert_eq!(updated_thread.pending_interactions.len(), 1);
                saw_crash_pending = true;
            }
            CoreEvent::InteractionResolved {
                updated_thread,
                resolution,
                ..
            } if updated_thread.id == agy_tid => {
                assert!(matches!(resolution, InteractionResolution::Settled { .. }));
                assert_eq!(updated_thread.pending_interactions.len(), 0);
                saw_crash_settled = true;
            }
            CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state: ThreadRunState::Idle,
                ..
            } if t == agy_tid && saw_crash_pending => {
                saw_crash_idle = true;
            }
            CoreEvent::TranscriptItemAppended {
                thread_id: t,
                item,
            } if t == agy_tid => {
                if let TranscriptItem::SystemNotice { content, .. } = item.item
                    && content.contains("agy ACP 进程已退出")
                    && content.contains("自动结清")
                {
                    saw_crash_notice = true;
                }
            }
            _ => {}
        }
    }
    assert!(
        saw_crash_pending && saw_crash_settled && saw_crash_notice && saw_crash_idle,
        "crash auto-settle incomplete: pending={saw_crash_pending} settled={saw_crash_settled} notice={saw_crash_notice} idle={saw_crash_idle}"
    );

    // Prove coexisting Codex and Pi threads remain healthy & unaffected after agy crash!
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(pi_tid.clone()),
            content: "pi still alive after agy crash".into(),
            harness: HarnessKind::Pi,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut pi_after_crash_ok = false;
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline && !pi_after_crash_ok {
        if let CoreEvent::ThreadStateUpdated {
            thread_id: t,
            state: ThreadRunState::Completed,
            ..
        } = wait_event(&handle, &mut guard).event
            && t == pi_tid
        {
            pi_after_crash_ok = true;
        }
    }
    assert!(
        pi_after_crash_ok,
        "coexisting Pi thread must stay alive after agy crash"
    );

    // Verify `session/cancel` hit wire log during StopTurn.
    let wire_log = std::fs::read_to_string(&agy_log_path).expect("read agy wire log");
    assert!(
        wire_log.contains("\"event\":\"session_cancel\""),
        "StopTurn must send ACP session/cancel notification on wire"
    );

    handle.shutdown();

    // Confirm SQLite inbox pending count is strictly 0 across all threads.
    let db = WorkbenchDb::open(&db_path).unwrap();
    let inbox = db.search_threads("", true, 0, 50, unix_epoch_ms()).unwrap();
    assert_eq!(
        inbox.total_matches, 0,
        "all pending interactions must be settled after StopTurn and agy crash"
    );
    let codex_meta = db
        .get_thread_metadata(&codex_tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(codex_meta.state, ThreadRunState::Completed);

    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

fn write_native_agy_summary_status(
    native_home: &std::path::Path,
    conversation_id: &str,
    status: &str,
    parent_conversation_id: &str,
) {
    let reader = FsAgyNativeStateReader::with_home(native_home);
    let db_path = reader.conversation_summaries_db_path();
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute(
        "CREATE TABLE IF NOT EXISTS conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            status TEXT NOT NULL DEFAULT '',
            parent_conversation_id TEXT NOT NULL DEFAULT ''
        )",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO conversation_summaries (conversation_id, status, parent_conversation_id)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(conversation_id) DO UPDATE SET
            status = excluded.status,
            parent_conversation_id = excluded.parent_conversation_id",
        rusqlite::params![conversation_id, status, parent_conversation_id],
    )
    .unwrap();
}

fn append_native_agy_transcript_line(
    native_home: &std::path::Path,
    native_sid: &str,
    entry: &serde_json::Value,
) {
    use std::io::Write as _;
    let reader = FsAgyNativeStateReader::with_home(native_home);
    let path = reader.transcript_jsonl_path(native_sid);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .unwrap();
    writeln!(f, "{}", serde_json::to_string(entry).unwrap()).unwrap();
    f.sync_all().unwrap();
}

#[test]
fn m3_03_agy_detached_tasks_daemon_cron_exclusion_kill_subagents_and_idempotent_wake_sync() {
    use crate::harness::agy::test_fixture::create_fake_agy_launch_config;
    use crate::process::ProcessJob;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-m3-03-bg-wake-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-m3-03");
    let native_home = dir.join("agy-home");
    let agy_dir = dir.join("agy-state");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&native_home).unwrap();
    let db_path = dir.join("workbench.db");

    let captured_job: Arc<Mutex<Option<Arc<ProcessJob>>>> = Arc::new(Mutex::new(None));
    let captured_job_f = Arc::clone(&captured_job);
    let agy_dir_c = agy_dir.clone();
    let ws_c = workspace.clone();

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let (cfg, _) = create_fake_agy_launch_config(
            &agy_dir_c,
            req.cwd.as_deref().unwrap_or(&ws_c),
            false,
        );
        let client = AgyClient::spawn(&cfg)?;
        *captured_job_f.lock().unwrap() = client.job();
        Ok(client)
    });

    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default()
            .with_agy_native_home(Some(native_home.clone()))
            .with_agy_idle_reclaim_timeout(None)
            .with_agy_wake_poll_interval(Duration::from_millis(40))
            .with_agy_wake_expect_timeout(Duration::from_secs(10)),
        None,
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

    // 1. Spawn finite run_command (task-1), daemon run_command (task-2, excluded),
    //    one-shot schedule (task-3), and recurring cron (task-4, excluded).
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "SPAWN_BG_AND_DAEMON_AND_CRON".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut thread_id = String::new();
    let mut native_sid = String::new();
    let mut saw_listening_state = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !saw_listening_state {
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
                native_session_id: Some(sid),
            } if t == thread_id => {
                native_sid = sid.clone();
                store.apply_native_session_updated(&t, Some(sid));
            }
            CoreEvent::AgyBackgroundStatusUpdated {
                thread_id: t,
                status,
            } if t == thread_id => {
                store.apply_agy_background_status_updated(t, status);
            }
            CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state,
                turn_metrics,
            } if t == thread_id => {
                if let ThreadRunState::Running { ref action_summary } = state
                    && action_summary.starts_with("后台监听中")
                {
                    saw_listening_state = true;
                }
                store.apply_thread_state_updated(&t, state, turn_metrics);
            }
            _ => {}
        }
    }
    assert!(!native_sid.is_empty());
    assert!(
        saw_listening_state,
        "foreground PromptCompleted must keep thread in '后台监听中' while finite detached tasks run"
    );
    let bg = store
        .agy_background_status_for(&thread_id)
        .expect("agy background status emitted");
    assert_eq!(
        bg.detached_task_count, 2,
        "must track ONLY finite run_command (task-1) + one-shot schedule (task-3), excluding IsDaemon (task-2) and CronExpression (task-4)"
    );
    assert!(bg.keepalive_active);
    let job = captured_job.lock().unwrap().clone().expect("job captured");
    assert!(
        !job.alive_pids().unwrap().is_empty(),
        "agy ACP process must remain alive after foreground prompt finishes with active background tasks"
    );

    // 2. Write incremental output into `.system_generated/tasks/task-1.log` -> verify ToolOutputDelta streams.
    let reader = FsAgyNativeStateReader::with_home(&native_home);
    let log_file = reader.task_log_path(&native_sid, "1");
    std::fs::create_dir_all(log_file.parent().unwrap()).unwrap();
    std::fs::write(&log_file, "running integration suite...\n").unwrap();

    let mut saw_log_delta = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !saw_log_delta {
        if let CoreEvent::ToolOutputDelta {
            thread_id: t,
            delta,
            ..
        } = wait_event(&handle, &mut guard).event
            && t == thread_id
            && delta.contains("running integration suite")
        {
            saw_log_delta = true;
        }
    }
    assert!(saw_log_delta, "task-1.log delta must stream via ToolOutputDelta");

    // 3. Cancel task-3 via `manage_task(Action=kill)` -> detached count drops 2 -> 1.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(thread_id.clone()),
            content: format!("KILL_BG_TASK:{native_sid}/task-3"),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut saw_killed_count_1 = false;
    while Instant::now() < deadline && !saw_killed_count_1 {
        if let CoreEvent::AgyBackgroundStatusUpdated {
            thread_id: t,
            status,
        } = wait_event(&handle, &mut guard).event
            && t == thread_id
        {
            if status.detached_task_count == 1 {
                saw_killed_count_1 = true;
            }
            store.apply_agy_background_status_updated(t, status);
        }
    }
    assert!(
        saw_killed_count_1,
        "manage_task(kill) must immediately drop detached_task_count from 2 to 1"
    );

    // 4. Spawn subagent `sub-audit-1` -> running_subagent_count becomes 1.
    write_native_agy_summary_status(&native_home, &native_sid, "CASCADE_RUN_STATUS_RUNNING", "");
    write_native_agy_summary_status(
        &native_home,
        "sub-audit-1",
        "CASCADE_RUN_STATUS_RUNNING",
        &native_sid,
    );
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(thread_id.clone()),
            content: "SPAWN_SUBAGENT:sub-audit-1".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut saw_subagent_tracked = false;
    while Instant::now() < deadline && !saw_subagent_tracked {
        if let CoreEvent::AgyBackgroundStatusUpdated {
            thread_id: t,
            status,
        } = wait_event(&handle, &mut guard).event
            && t == thread_id
        {
            if status.detached_task_count == 1 && status.running_subagent_count == 1 {
                saw_subagent_tracked = true;
            }
            store.apply_agy_background_status_updated(t, status);
        }
    }
    assert!(
        saw_subagent_tracked,
        "invoke_subagent must track running_subagent_count=1 alongside task-1"
    );

    // 5. Settle subagent `sub-audit-1` to IDLE in native SQLite -> subagent settles and wake_observing arms.
    write_native_agy_summary_status(
        &native_home,
        "sub-audit-1",
        "CASCADE_RUN_STATUS_IDLE",
        &native_sid,
    );
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut saw_subagent_settled = false;
    while Instant::now() < deadline && !saw_subagent_settled {
        if let CoreEvent::AgyBackgroundStatusUpdated {
            thread_id: t,
            status,
        } = wait_event(&handle, &mut guard).event
            && t == thread_id
        {
            if status.running_subagent_count == 0 && status.wake_observing {
                saw_subagent_settled = true;
            }
            store.apply_agy_background_status_updated(t, status);
        }
    }
    assert!(
        saw_subagent_settled,
        "settling native subagent to IDLE must decrement running_subagent_count and arm wake_observing"
    );

    // 6. Write background task-1 settlement (`SYSTEM_MESSAGE`) + autonomous wake reply (`PLANNER_RESPONSE`)
    //    to native `transcript.jsonl` and mark parent session `CASCADE_RUN_STATUS_IDLE`.
    append_native_agy_transcript_line(
        &native_home,
        &native_sid,
        &serde_json::json!({
            "step_index": 5,
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "content": format!("[Message] sender={native_sid}/task-1\nTask id \"{native_sid}/task-1\" finished with result: Command exited with code 0\n24 tests passed\n</SYSTEM_MESSAGE>")
        }),
    );
    append_native_agy_transcript_line(
        &native_home,
        &native_sid,
        &serde_json::json!({
            "step_index": 6,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "thinking": "Summarize settled background task and subagent results.",
            "content": "自主唤醒总结：后台任务 task-1 已成功结清（24 tests passed），子代理审计完成。"
        }),
    );
    write_native_agy_summary_status(&native_home, &native_sid, "CASCADE_RUN_STATUS_IDLE", "");

    let mut saw_wake_reply = false;
    let mut saw_settlement_notice = false;
    let mut saw_completed_after_wake = false;
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline && !(saw_wake_reply && saw_settlement_notice && saw_completed_after_wake)
    {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::TranscriptItemUpserted {
                thread_id: t,
                item,
            } if t == thread_id => match &item.item {
                TranscriptItem::AssistantMessage { content, .. }
                    if content.contains("自主唤醒总结：后台任务 task-1 已成功结清") =>
                {
                    saw_wake_reply = true;
                }
                TranscriptItem::SystemNotice { content, .. }
                    if content.contains("task-1") && content.contains("finished") =>
                {
                    saw_settlement_notice = true;
                }
                _ => {}
            },
            CoreEvent::AgyBackgroundStatusUpdated {
                thread_id: t,
                status,
            } if t == thread_id => {
                store.apply_agy_background_status_updated(t, status);
            }
            CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state: ThreadRunState::Completed,
                ..
            } if t == thread_id => {
                saw_completed_after_wake = true;
            }
            _ => {}
        }
    }
    assert!(saw_settlement_notice, "background task settlement notice must sync to transcript");
    assert!(saw_wake_reply, "autonomous wake reply must sync to transcript");
    assert!(
        saw_completed_after_wake,
        "thread state must transition from '后台监听中' to Completed after wake settles"
    );
    let final_bg = store.agy_background_status_for(&thread_id).unwrap();
    assert_eq!(final_bg.detached_task_count, 0);
    assert_eq!(final_bg.running_subagent_count, 0);
    assert!(!final_bg.wake_observing);
    assert!(!final_bg.keepalive_active);

    // Wait several extra poll intervals and verify strict idempotency (zero duplicate rows in SQLite).
    thread::sleep(Duration::from_millis(200));
    handle.shutdown();

    let db = WorkbenchDb::open(&db_path).unwrap();
    let tail = db.load_transcript_tail(&thread_id, 100).unwrap();
    let wake_count = tail
        .items
        .iter()
        .filter(|s| match &s.item {
            TranscriptItem::AssistantMessage { content, .. } => {
                content.contains("自主唤醒总结：后台任务 task-1 已成功结清")
            }
            _ => false,
        })
        .count();
    let settle_notice_count = tail
        .items
        .iter()
        .filter(|s| match &s.item {
            TranscriptItem::SystemNotice { content, .. } => {
                content.contains("task-1") && content.contains("finished")
            }
            _ => false,
        })
        .count();
    assert_eq!(wake_count, 1, "autonomous wake reply must be persisted strictly once");
    assert_eq!(
        settle_notice_count, 1,
        "background settlement notice must be persisted strictly once"
    );

    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn m3_04_agy_unknown_and_active_background_block_auto_and_manual_reclaim_then_idle_reclaims_to_zero_and_cold_resumes()
{
    use crate::harness::agy::test_fixture::create_fake_agy_launch_config;
    use crate::process::ProcessJob;
    use std::sync::atomic::AtomicUsize;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-m3-04-keepalive-reclaim-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-m3-04");
    let native_home = dir.join("agy-home");
    let agy_dir = dir.join("agy-state");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&native_home).unwrap();
    let db_path = dir.join("workbench.db");
    let (_, log_path) = create_fake_agy_launch_config(&agy_dir, &workspace, true);

    let spawn_count = Arc::new(AtomicUsize::new(0));
    let spawn_count_f = Arc::clone(&spawn_count);
    let first_job: Arc<Mutex<Option<Arc<ProcessJob>>>> = Arc::new(Mutex::new(None));
    let first_job_f = Arc::clone(&first_job);
    let agy_dir_c = agy_dir.clone();
    let ws_c = workspace.clone();

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let n = spawn_count_f.fetch_add(1, Ordering::SeqCst) + 1;
        let (cfg, _) = create_fake_agy_launch_config(
            &agy_dir_c,
            req.cwd.as_deref().unwrap_or(&ws_c),
            n == 1,
        );
        let client = AgyClient::spawn(&cfg)?;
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

    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default()
            .with_agy_native_home(Some(native_home.clone()))
            .with_agy_idle_reclaim_timeout(Some(Duration::from_millis(180)))
            .with_agy_wake_poll_interval(Duration::from_millis(40))
            .with_agy_wake_expect_timeout(Duration::from_secs(10)),
        None,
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

    // 1. Start turn 1 with NO `conversation_summaries.db` -> native status is strictly `Unknown`!
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "建立原生会话但无状态库".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut thread_id = String::new();
    let mut orig_sid = String::new();
    let mut saw_completed = false;
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline && !saw_completed {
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
                native_session_id: Some(sid),
            } if t == thread_id => {
                orig_sid = sid.clone();
                store.apply_native_session_updated(&t, Some(sid));
            }
            CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state: ThreadRunState::Completed,
                turn_metrics,
            } if t == thread_id => {
                store.apply_thread_state_updated(&t, ThreadRunState::Completed, turn_metrics);
                saw_completed = true;
            }
            _ => {}
        }
    }
    assert!(saw_completed && !orig_sid.is_empty());
    let job1 = first_job.lock().unwrap().clone().expect("job1 captured");
    assert!(job1.alive_pids().unwrap().len() >= 2);

    // 2. Auto idle reclaim fires -> MUST be hard-blocked by `UnknownBackgroundTasks`!
    let mut saw_auto_unknown_block = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !saw_auto_unknown_block {
        if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
            && report.harness == HarnessKind::Agy
            && report.phase == ReclaimPhase::Blocked
            && report.auto_triggered
        {
            let kinds: Vec<ReclaimBlockerKind> =
                report.blockers.iter().map(|b| b.kind).collect();
            assert!(
                kinds.contains(&ReclaimBlockerKind::UnknownBackgroundTasks),
                "missing DB must trigger UnknownBackgroundTasks keepalive block, got {kinds:?}"
            );
            assert!(report.process_running);
            store.apply_process_reclaim_updated(report);
            saw_auto_unknown_block = true;
        }
    }
    assert!(saw_auto_unknown_block, "auto idle reclaim must be blocked when native status is Unknown");
    assert!(
        job1.alive_pids().unwrap().len() >= 2,
        "agy process tree MUST stay alive when native status is Unknown"
    );

    // 3. Manual reclaim with unrecognized DB status `""` -> STILL blocked by `UnknownBackgroundTasks`!
    write_native_agy_summary_status(&native_home, &orig_sid, "", "");
    handle
        .try_send(UiCommand::ReclaimIdleProcess {
            harness: HarnessKind::Agy,
        })
        .unwrap();
    let mut saw_manual_unknown_block = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !saw_manual_unknown_block {
        if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
            && report.harness == HarnessKind::Agy
            && report.phase == ReclaimPhase::Blocked
            && !report.auto_triggered
        {
            assert!(
                report
                    .blockers
                    .iter()
                    .any(|b| b.kind == ReclaimBlockerKind::UnknownBackgroundTasks)
            );
            saw_manual_unknown_block = true;
        }
    }
    assert!(saw_manual_unknown_block);

    // 4. Native status `RUNNING` -> blocked by `ActiveBackgroundTasks`!
    write_native_agy_summary_status(&native_home, &orig_sid, "CASCADE_RUN_STATUS_RUNNING", "");
    handle
        .try_send(UiCommand::ReclaimIdleProcess {
            harness: HarnessKind::Agy,
        })
        .unwrap();
    let mut saw_running_block = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !saw_running_block {
        if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
            && report.harness == HarnessKind::Agy
            && report.phase == ReclaimPhase::Blocked
            && !report.auto_triggered
        {
            assert!(
                report
                    .blockers
                    .iter()
                    .any(|b| b.kind == ReclaimBlockerKind::ActiveBackgroundTasks)
            );
            saw_running_block = true;
        }
    }
    assert!(saw_running_block);

    // 5. Detached task + wake observation window BOTH block reclaim even if DB flips to IDLE prematurely!
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(thread_id.clone()),
            content: "SPAWN_BG_AND_DAEMON_AND_CRON".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        if let CoreEvent::ThreadStateUpdated {
            thread_id: t,
            state: ThreadRunState::Running { action_summary },
            ..
        } = wait_event(&handle, &mut guard).event
            && t == thread_id
            && action_summary.starts_with("后台监听中")
        {
            break;
        }
    }
    // Kill task-3 so only task-1 remains; flip DB to IDLE -> local detached task-1 STILL blocks!
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(thread_id.clone()),
            content: format!("KILL_BG_TASK:{orig_sid}/task-3"),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        if let CoreEvent::AgyBackgroundStatusUpdated {
            thread_id: t,
            status,
        } = wait_event(&handle, &mut guard).event
            && t == thread_id
            && status.detached_task_count == 1
        {
            break;
        }
    }
    write_native_agy_summary_status(&native_home, &orig_sid, "CASCADE_RUN_STATUS_IDLE", "");
    handle
        .try_send(UiCommand::ReclaimIdleProcess {
            harness: HarnessKind::Agy,
        })
        .unwrap();
    let mut saw_detached_block = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !saw_detached_block {
        if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
            && report.harness == HarnessKind::Agy
            && report.phase == ReclaimPhase::Blocked
            && !report.auto_triggered
        {
            assert!(
                report
                    .blockers
                    .iter()
                    .any(|b| b.kind == ReclaimBlockerKind::ActiveBackgroundTasks
                        && b.detail.contains("脱离后台任务"))
            );
            saw_detached_block = true;
        }
    }
    assert!(saw_detached_block);

    // Settle task-1 WITHOUT wake reply yet -> wake_observing MUST still block reclaim!
    append_native_agy_transcript_line(
        &native_home,
        &orig_sid,
        &serde_json::json!({
            "step_index": 10,
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "content": format!("[Message] sender={orig_sid}/task-1\nTask id \"{orig_sid}/task-1\" finished with result: Command exited with code 0\nok\n</SYSTEM_MESSAGE>")
        }),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let CoreEvent::AgyBackgroundStatusUpdated {
            thread_id: t,
            status,
        } = wait_event(&handle, &mut guard).event
            && t == thread_id
            && status.detached_task_count == 0
            && status.wake_observing
        {
            break;
        }
    }
    handle
        .try_send(UiCommand::ReclaimIdleProcess {
            harness: HarnessKind::Agy,
        })
        .unwrap();
    let mut saw_wake_block = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !saw_wake_block {
        if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
            && report.harness == HarnessKind::Agy
            && report.phase == ReclaimPhase::Blocked
            && !report.auto_triggered
        {
            assert!(
                report
                    .blockers
                    .iter()
                    .any(|b| b.kind == ReclaimBlockerKind::ActiveBackgroundTasks
                        && b.detail.contains("自主唤醒"))
            );
            saw_wake_block = true;
        }
    }
    assert!(saw_wake_block);

    // 6. Publish wake reply with native IDLE -> wake clears -> auto idle reclaim drains Job Object to 0!
    append_native_agy_transcript_line(
        &native_home,
        &orig_sid,
        &serde_json::json!({
            "step_index": 11,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "content": "后台任务结清完毕，现可安全空闲回收。"
        }),
    );

    let mut saw_auto_reclaimed = false;
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline && !saw_auto_reclaimed {
        if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
            && report.harness == HarnessKind::Agy
            && report.phase == ReclaimPhase::Reclaimed
        {
            assert!(report.auto_triggered);
            assert_eq!(report.alive_child_processes, 0);
            assert!(!report.process_running);
            store.apply_process_reclaim_updated(report);
            saw_auto_reclaimed = true;
        }
    }
    assert!(
        saw_auto_reclaimed,
        "once background task + wake window settle and native is IDLE, agy must auto-reclaim"
    );
    assert!(
        job1.alive_pids().unwrap().is_empty(),
        "Job Object (root + grandchild) MUST drain to 0 survivors after agy idle reclaim"
    );
    assert_eq!(spawn_count.load(Ordering::SeqCst), 1);

    // 7. Send next prompt -> cold-resumes exact `orig_sid` via `session/load` and records `resume_latency_ms`!
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(thread_id.clone()),
            content: "冷续原会话并核对耗时".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut resumed_sid = None;
    let mut resume_latency = None;
    let mut final_reply = String::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ProcessReclaimUpdated(report)
                if report.harness == HarnessKind::Agy =>
            {
                if report.last_resume_latency_ms.is_some() {
                    resumed_sid = report.last_resumed_session_id.clone();
                    resume_latency = report.last_resume_latency_ms;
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
            } if t == thread_id => break,
            _ => {}
        }
    }
    assert_eq!(spawn_count.load(Ordering::SeqCst), 2);
    assert_eq!(resumed_sid.as_deref(), Some(orig_sid.as_str()));
    assert!(resume_latency.is_some(), "cold resume must report resume_latency_ms");
    assert!(
        final_reply.contains(&format!("AGY_ECHO({orig_sid}): 冷续原会话并核对耗时")),
        "cold resume reply must come from original native session, got: {final_reply}"
    );
    let agy_card = store.process_reclaim_for(HarnessKind::Agy);
    assert_eq!(agy_card.last_resumed_session_id.as_deref(), Some(orig_sid.as_str()));
    assert!(agy_card.last_resume_latency_ms.is_some());

    handle.shutdown();

    let wire_log = std::fs::read_to_string(&log_path).expect("read agy wire log");
    assert_eq!(
        wire_log
            .lines()
            .filter(|l| l.contains("\"method\":\"session/new\""))
            .count(),
        1
    );
    assert_eq!(
        wire_log
            .lines()
            .filter(|l| l.contains("\"method\":\"session/load\"") && l.contains(&orig_sid))
            .count(),
        1
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn m3_04_agy_mid_reclaim_prompt_buffers_drains_job_to_zero_session_load_resumes_and_records_latency()
{
    use crate::harness::agy::test_fixture::create_fake_agy_launch_config;
    use crate::process::ProcessJob;
    use std::sync::atomic::AtomicUsize;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-m3-04-mid-reclaim-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-m3-04-mid");
    let native_home = dir.join("agy-home");
    let agy_dir = dir.join("agy-state");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&native_home).unwrap();
    let db_path = dir.join("workbench.db");

    let spawn_count = Arc::new(AtomicUsize::new(0));
    let spawn_count_f = Arc::clone(&spawn_count);
    let first_job: Arc<Mutex<Option<Arc<ProcessJob>>>> = Arc::new(Mutex::new(None));
    let first_job_f = Arc::clone(&first_job);
    let agy_dir_c = agy_dir.clone();
    let ws_c = workspace.clone();

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let n = spawn_count_f.fetch_add(1, Ordering::SeqCst) + 1;
        let (mut cfg, _) = create_fake_agy_launch_config(
            &agy_dir_c,
            req.cwd.as_deref().unwrap_or(&ws_c),
            n == 1,
        );
        if n == 1 {
            cfg.env
                .push(("FAKE_AGY_EXIT_DELAY_MS".to_string(), "280".to_string()));
        }
        let client = AgyClient::spawn(&cfg)?;
        if n == 1 {
            let job = client.job().expect("job1");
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

    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path,
        CoreRuntimeConfig::default()
            .with_agy_native_home(Some(native_home.clone()))
            .with_agy_idle_reclaim_timeout(None),
        None,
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

    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "建立 agy 会话以测回收途中暂存".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut thread_id = String::new();
    let mut orig_sid = String::new();
    loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => thread_id = thread.id,
            CoreEvent::NativeSessionUpdated {
                thread_id: t,
                native_session_id: Some(sid),
            } if t == thread_id => orig_sid = sid,
            CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state: ThreadRunState::Completed,
                ..
            } if t == thread_id => break,
            _ => {}
        }
    }
    assert!(!orig_sid.is_empty());
    write_native_agy_summary_status(&native_home, &orig_sid, "CASCADE_RUN_STATUS_IDLE", "");
    let job1 = first_job.lock().unwrap().clone().expect("job1 captured");
    assert!(job1.alive_pids().unwrap().len() >= 2);

    // Trigger manual agy reclaim; as soon as `Reclaiming` arrives, send a new prompt!
    handle
        .try_send(UiCommand::ReclaimIdleProcess {
            harness: HarnessKind::Agy,
        })
        .unwrap();
    loop {
        if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
            && report.harness == HarnessKind::Agy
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
            content: "agy 回收途中暂存消息".into(),
            harness: HarnessKind::Agy,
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
            CoreEvent::ProcessReclaimUpdated(report) if report.harness == HarnessKind::Agy => {
                if report.phase == ReclaimPhase::Reclaiming && report.queued_prompts == 1 {
                    assert_eq!(spawn_count.load(Ordering::SeqCst), 1);
                    saw_queued_during_reclaim = true;
                } else if report.phase == ReclaimPhase::Reclaimed {
                    assert_eq!(report.alive_child_processes, 0);
                    assert!(job1.alive_pids().unwrap().is_empty());
                    saw_reclaimed_zero = true;
                } else if report.phase == ReclaimPhase::Idle
                    && let Some(latency_ms) = report.last_resume_latency_ms
                {
                    assert_eq!(
                        report.last_resumed_session_id.as_deref(),
                        Some(orig_sid.as_str())
                    );
                    assert!(latency_ms >= 10, "expected measurable wait+cold-resume latency, got {latency_ms}");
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

    assert!(saw_queued_during_reclaim, "prompt must queue serially during agy Reclaiming");
    assert!(saw_reclaimed_zero, "old agy Job Object must drain to 0 survivors");
    assert!(saw_resumed_with_latency, "cold resume must emit resume_latency_ms");
    assert!(
        final_reply.contains(&format!("AGY_ECHO({orig_sid}): agy 回收途中暂存消息")),
        "queued prompt must run on resumed original session, got: {final_reply}"
    );
    assert_eq!(spawn_count.load(Ordering::SeqCst), 2);

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r014_agy_stop_turn_flushes_in_flight_thought_and_text_to_sqlite() {
    use crate::harness::agy::test_fixture::create_fake_agy_launch_config;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-r014-stop-flush-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-r014-flush");
    let agy_dir = dir.join("agy-state");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");

    let agy_dir_c = agy_dir.clone();
    let ws_c = workspace.clone();
    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let (cfg, _) = create_fake_agy_launch_config(
            &agy_dir_c,
            req.cwd.as_deref().unwrap_or(&ws_c),
            false,
        );
        AgyClient::spawn(&cfg)
    });

    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default().with_agy_idle_reclaim_timeout(None),
        None,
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
            content: "STREAM_HOLD_FOR_STOP".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut thread_id = String::new();
    let mut saw_stream_delta = false;
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline && !saw_stream_delta {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => thread_id = thread.id,
            CoreEvent::StreamTextDelta {
                thread_id: t,
                delta,
                ..
            } if t == thread_id && delta.contains("Partial agy streamed reply before StopTurn") =>
            {
                saw_stream_delta = true;
            }
            _ => {}
        }
    }
    assert!(saw_stream_delta, "must observe in-flight streamed agy text before StopTurn");

    // Trigger StopTurn while partial text is still purely in-flight (not yet completed).
    handle
        .try_send(UiCommand::StopTurn {
            thread_id: thread_id.clone(),
        })
        .unwrap();

    let mut saw_flushed_upsert = false;
    let mut saw_turn_stopped = false;
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline && !saw_turn_stopped {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::TranscriptItemUpserted {
                thread_id: t,
                item,
            } if t == thread_id => {
                if let TranscriptItem::AssistantMessage {
                    content,
                    is_streaming,
                    ..
                } = item.item
                    && content.contains("Partial agy streamed reply before StopTurn")
                    && !is_streaming
                {
                    saw_flushed_upsert = true;
                }
            }
            CoreEvent::TurnStopped { updated_thread, .. } if updated_thread.id == thread_id => {
                saw_turn_stopped = true;
            }
            _ => {}
        }
    }
    assert!(saw_flushed_upsert, "StopTurn must flush in-flight agy text before removing active turn");
    assert!(saw_turn_stopped);

    handle.shutdown();

    // Re-open SQLite directly and assert BOTH thought & partial text survived StopTurn!
    let db = WorkbenchDb::open(&db_path).unwrap();
    let tail = db.load_transcript_tail(&thread_id, 40).unwrap();
    let has_persisted_thought = tail.items.iter().any(|s| match &s.item {
        TranscriptItem::ToolCall(rec) if rec.tool_name == "reasoning" => {
            matches!(&rec.payload, ToolPayload::Text { detail } if detail.contains("Inspecting reclaim state before stop."))
        }
        _ => false,
    });
    let has_persisted_partial_text = tail.items.iter().any(|s| match &s.item {
        TranscriptItem::AssistantMessage {
            content,
            is_streaming,
            ..
        } => content.contains("Partial agy streamed reply before StopTurn") && !is_streaming,
        _ => false,
    });
    assert!(
        has_persisted_thought,
        "SQLite must preserve agy thought block flushed before StopTurn"
    );
    assert!(
        has_persisted_partial_text,
        "SQLite must preserve agy partial streamed text flushed before StopTurn"
    );

    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v3_08_agy_cold_resume_session_load_drains_2500_frames_without_deadlock_and_delivers_controls_and_interactions()
{
    use crate::harness::agy::test_fixture::create_fake_agy_launch_config;
    use crate::model::InteractionPayload;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-v3-08-session-load-2500-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-v3-08");
    let agy_dir = dir.join("agy-state");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");
    let (_, log_path) = create_fake_agy_launch_config(&agy_dir, &workspace, false);

    let make_agy_factory = |agy_dir: PathBuf,
                            workspace: PathBuf,
                            replay_count: Option<usize>,
                            interleave: bool|
     -> AgyClientFactory {
        Arc::new(move |req: &AgySessionLaunchRequest| {
            let (mut cfg, _) = create_fake_agy_launch_config(
                &agy_dir,
                req.cwd.as_deref().unwrap_or(&workspace),
                false,
            );
            if let Some(count) = replay_count {
                cfg.env
                    .push(("FAKE_AGY_LOAD_REPLAY_COUNT".to_string(), count.to_string()));
            }
            if interleave {
                cfg.env
                    .push(("FAKE_AGY_LOAD_INTERLEAVE_EVENTS".to_string(), "1".to_string()));
            }
            AgyClient::spawn(&cfg)
        })
    };

    // Session 1: establish persisted agy thread & native session ID, then shut down.
    let handle1 = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default().with_agy_idle_reclaim_timeout(None),
        None,
        None,
        Some(make_agy_factory(agy_dir.clone(), workspace.clone(), None, false)),
    );
    let mut guard1 = EventSeqGuard::new();
    handle1
        .try_send(UiCommand::OpenWorkspace {
            path: workspace.to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle1, &mut guard1).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };
    handle1
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "初始会话建连".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut thread_id = String::new();
    let mut native_sid = String::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        match wait_event(&handle1, &mut guard1).event {
            CoreEvent::PromptSubmitted { thread, .. } => thread_id = thread.id,
            CoreEvent::NativeSessionUpdated {
                thread_id: t,
                native_session_id: Some(sid),
            } if t == thread_id => native_sid = sid,
            CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state: ThreadRunState::Completed,
                ..
            } if t == thread_id => break,
            _ => {}
        }
    }
    assert!(!thread_id.is_empty() && !native_sid.is_empty());
    handle1.shutdown();

    // Session 2: cold-resume with 2,500 replayed history frames (> 1024 capacity) interleaved
    // with available_commands_update, plan, mode/config/title/usage updates, permission & elicitation!
    let handle2 = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default().with_agy_idle_reclaim_timeout(None),
        None,
        None,
        Some(make_agy_factory(agy_dir, workspace, Some(2500), true)),
    );
    let mut guard2 = EventSeqGuard::new();
    handle2
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(thread_id.clone()),
            content: "校验2500帧冷续无死锁".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut saw_mode_plan = false;
    let mut saw_title = false;
    let mut saw_usage_9000 = false;
    let mut saw_models = false;
    let mut saw_permission_card = false;
    let mut saw_elicitation_card = false;
    let mut resolved_interactions = 0usize;
    let mut resumed_reply = String::new();

    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        match wait_event(&handle2, &mut guard2).event {
            CoreEvent::ModelsLoaded {
                harness: HarnessKind::Agy,
                models,
            } if !models.is_empty() => {
                saw_models = true;
            }
            CoreEvent::SessionModeUpdated {
                thread_id: t,
                mode_id,
            } if t == thread_id && mode_id == "plan" => {
                saw_mode_plan = true;
            }
            CoreEvent::ThreadTitleUpdated {
                thread_id: t,
                title,
            } if t == thread_id && title == "冷续超长回放核验" => {
                saw_title = true;
            }
            CoreEvent::TurnMetricsUpdated {
                thread_id: t,
                turn_metrics,
            } if t == thread_id && turn_metrics.context_used_tokens == Some(9000) => {
                saw_usage_9000 = true;
            }
            CoreEvent::InteractionRequested {
                updated_thread,
                item,
            } if updated_thread.id == thread_id => {
                if let TranscriptItem::Interaction { card, .. } = item.item {
                    match card.payload {
                        InteractionPayload::Approval(ref detail) => {
                            assert_eq!(detail.command.as_deref(), Some("cargo test --lib"));
                            saw_permission_card = true;
                            handle2
                                .try_send(UiCommand::ResolveApproval {
                                    thread_id: thread_id.clone(),
                                    interaction_id: card.id,
                                    approved: true,
                                    note: None,
                                })
                                .unwrap();
                        }
                        InteractionPayload::Question(ref detail) => {
                            assert!(detail.prompt.contains("Select environment"));
                            saw_elicitation_card = true;
                            handle2
                                .try_send(UiCommand::ResolveQuestion {
                                    thread_id: thread_id.clone(),
                                    interaction_id: card.id,
                                    selected_options: vec!["opt-0".into()],
                                    free_text: None,
                                })
                                .unwrap();
                        }
                    }
                }
            }
            CoreEvent::InteractionResolved { updated_thread, .. }
                if updated_thread.id == thread_id =>
            {
                resolved_interactions += 1;
            }
            CoreEvent::TranscriptItemUpserted {
                thread_id: t,
                item,
            } if t == thread_id => {
                if let TranscriptItem::AssistantMessage { content, .. } = item.item
                    && content.contains("校验2500帧冷续无死锁")
                {
                    resumed_reply = content;
                }
            }
            _ => {}
        }
        if saw_mode_plan
            && saw_title
            && saw_usage_9000
            && saw_models
            && saw_permission_card
            && saw_elicitation_card
            && resolved_interactions >= 2
            && !resumed_reply.is_empty()
        {
            break;
        }
    }

    assert!(saw_models, "ModelsLoaded must be preserved during 2500-frame session/load");
    assert!(saw_mode_plan, "ModeUpdate('plan') must be preserved during 2500-frame session/load");
    assert!(saw_title, "SessionInfo title must be preserved during 2500-frame session/load");
    assert!(saw_usage_9000, "UsageContext(9000) must be preserved during 2500-frame session/load");
    assert!(
        saw_permission_card,
        "PermissionRequested interleaved during 2500-frame session/load must reach CoreWorker"
    );
    assert!(
        saw_elicitation_card,
        "ElicitationRequested interleaved during 2500-frame session/load must reach CoreWorker"
    );
    assert_eq!(resolved_interactions, 2, "both preserved interactions must resolve cleanly");
    assert!(
        resumed_reply.contains(&format!("AGY_ECHO({native_sid}): 校验2500帧冷续无死锁")),
        "post-load prompt must succeed on resumed native session, got: {resumed_reply}"
    );

    // Wait briefly for fake agy to log both JSON-RPC replies before shutdown.
    let log_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < log_deadline {
        if let Ok(text) = std::fs::read_to_string(&log_path)
            && text.contains("\"event\":\"server_request_reply\",\"id\":701")
            && text.contains("\"event\":\"server_request_reply\",\"id\":702")
        {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    handle2.shutdown();

    let wire_log = std::fs::read_to_string(&log_path).expect("read agy wire log");
    assert!(
        wire_log.contains("\"event\":\"server_request_reply\",\"id\":701")
            && wire_log.contains("\"optionId\":\"allow-once\""),
        "preserved permission request 701 must receive allow-once reply on wire"
    );
    assert!(
        wire_log.contains("\"event\":\"server_request_reply\",\"id\":702")
            && wire_log.contains("\"env\":\"staging\""),
        "preserved elicitation request 702 must receive staging reply on wire"
    );

    // Verify SQLite has ZERO leaked `[replayed history` messages or `Replayed read` tool calls!
    let db = WorkbenchDb::open(&db_path).unwrap();
    let tail = db.load_transcript_tail(&thread_id, 200).unwrap();
    let leaked = tail.items.iter().any(|s| match &s.item {
        TranscriptItem::AssistantMessage { content, .. }
        | TranscriptItem::UserMessage { content, .. } => content.contains("[replayed history"),
        TranscriptItem::ToolCall(rec) => {
            rec.summary.contains("Replayed read")
                || matches!(&rec.payload, ToolPayload::Text { detail } if detail.contains("[replayed history"))
                || matches!(&rec.payload, ToolPayload::ReadResult { preview, .. } if preview.contains("[replayed history"))
        }
        _ => false,
    });
    assert!(
        !leaked,
        "2500 historical replay frames during session/load must be completely drained from SQLite"
    );

    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v3_04_agy_runtime_rejects_invalid_model_and_unsupported_thinking_level() {
    use crate::harness::agy::test_fixture::create_fake_agy_launch_config;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-v304-agy-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");
    let agy_dir = dir.join("agy-state");

    let ws_clone = workspace.clone();
    let agy_dir_clone = agy_dir.clone();
    let agy_factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let (cfg, _) = create_fake_agy_launch_config(
            &agy_dir_clone,
            req.cwd.as_deref().unwrap_or(&ws_clone),
            false,
        );
        AgyClient::spawn(&cfg)
    });

    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path,
        CoreRuntimeConfig::default(),
        None,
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

    // 1. Unknown model_id MUST error (never silently skip and return Ok).
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "invalid model test".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-does-not-exist".into()),
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let model_err = loop {
        if let CoreEvent::Error { operation, message } = wait_event(&handle, &mut guard).event
            && operation == "AgySubmitPrompt"
        {
            break message;
        }
    };
    assert!(
        model_err.contains("gemini-does-not-exist"),
        "expected explicit invalid agy model error, got: {model_err}"
    );

    // 2. Unsupported thinking_level (`Off` is not in fake agy's low/medium/high/xhigh options) MUST error.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: None,
            content: "unsupported off thinking test".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-4-neon".into()),
            thinking_level: Some(ThinkingLevel::Off),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let thinking_err = loop {
        if let CoreEvent::Error { operation, message } = wait_event(&handle, &mut guard).event
            && operation == "AgySubmitPrompt"
        {
            break message;
        }
    };
    assert!(
        thinking_err.contains("off"),
        "expected explicit unsupported agy thinking_level error, got: {thinking_err}"
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v3_12_agy_plan_overwrites_without_transcript_spam_and_never_blocks_gate4_reclaim() {
    use crate::harness::agy::test_fixture::create_fake_agy_launch_config;
    use crate::model::{AgyPlanStepStatus, WorkbenchStore};
    use crate::process::ProcessJob;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-v3-12-agy-plan-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-v3-12");
    let native_home = dir.join("agy-home");
    let agy_dir = dir.join("agy-state");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&native_home).unwrap();
    let db_path = dir.join("workbench.db");

    let last_job: Arc<Mutex<Option<Arc<ProcessJob>>>> = Arc::new(Mutex::new(None));
    let last_job_for_factory = Arc::clone(&last_job);
    let agy_dir_c = agy_dir.clone();
    let ws_c = workspace.clone();

    let agy_factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let (cfg, _) = create_fake_agy_launch_config(
            &agy_dir_c,
            req.cwd.as_deref().unwrap_or(&ws_c),
            false,
        );
        let client = AgyClient::spawn(&cfg)?;
        *last_job_for_factory.lock().unwrap() = client.job();
        Ok(client)
    });

    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default()
            .with_agy_native_home(Some(native_home.clone()))
            .with_agy_idle_reclaim_timeout(None),
        None,
        None,
        Some(agy_factory),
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

    // 1. Trigger two standard ACP `plan` frames in one turn (with unfinished steps remaining).
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "PLAN_UPDATES".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut thread_id = String::new();
    let mut native_sid = String::new();
    let mut plan_events = 0usize;
    let mut saw_completed = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !saw_completed {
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
                native_session_id: Some(sid),
            } if t == thread_id => {
                native_sid = sid;
            }
            CoreEvent::AgyPlanUpdated { thread_id: t, plan } if t == thread_id => {
                plan_events += 1;
                store.apply_agy_plan_updated(t, plan);
            }
            CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state: ThreadRunState::Completed,
                ..
            } if t == thread_id => {
                saw_completed = true;
            }
            _ => {}
        }
    }
    assert!(saw_completed, "PLAN_UPDATES turn must complete");
    assert_eq!(
        plan_events, 2,
        "both plan snapshots must arrive via CoreEvent::AgyPlanUpdated"
    );

    let latest_plan = store
        .agy_plan_for(&thread_id)
        .expect("latest plan snapshot stored");
    assert_eq!(latest_plan.total_count(), 3);
    assert_eq!(latest_plan.completed_count(), 2);
    assert_eq!(latest_plan.entries[2].status, AgyPlanStepStatus::InProgress);
    assert_eq!(latest_plan.header_summary(), "计划 2/3 · 核对冷续逻辑");

    // Verify ZERO plan/tool spam items in SQLite transcript (only user + final assistant).
    {
        let db = WorkbenchDb::open(&db_path).unwrap();
        let tail = db.load_transcript_tail(&thread_id, 50).unwrap();
        let tool_count = tail
            .items
            .iter()
            .filter(|s| matches!(s.item, TranscriptItem::ToolCall(_)))
            .count();
        assert_eq!(
            tool_count, 0,
            "standard ACP plan frames must not emit transcript tool bubbles"
        );
    }

    // 2. With unfinished plan step (`in_progress`) still present and native status IDLE,
    //    Gate-4 idle reclaim MUST NOT be blocked!
    write_native_agy_summary_status(&native_home, &native_sid, "CASCADE_RUN_STATUS_IDLE", "");
    handle
        .try_send(UiCommand::ReclaimIdleProcess {
            harness: HarnessKind::Agy,
        })
        .unwrap();
    let mut saw_reclaimed = false;
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline && !saw_reclaimed {
        if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
            && report.harness == HarnessKind::Agy
        {
            assert_ne!(
                report.phase,
                ReclaimPhase::Blocked,
                "unfinished plan snapshot must NEVER block Gate-4 reclaim, got blockers: {:?}",
                report.blockers
            );
            if report.phase == ReclaimPhase::Reclaimed {
                assert_eq!(report.alive_child_processes, 0);
                saw_reclaimed = true;
            }
        }
    }
    assert!(
        saw_reclaimed,
        "agy reclaim must succeed despite unfinished plan entries"
    );
    if let Some(job) = last_job.lock().unwrap().clone() {
        assert!(job.alive_pids().unwrap().is_empty());
    }

    // 3. Cold-resume and run real `agy.EXE v1.5.30` `update_steps` tool_call fallback twice in one turn.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(thread_id.clone()),
            content: "UPDATE_STEPS_PLAN".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut saw_second_completed = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !saw_second_completed {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::AgyPlanUpdated { thread_id: t, plan } if t == thread_id => {
                store.apply_agy_plan_updated(t, plan);
            }
            CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state: ThreadRunState::Completed,
                ..
            } if t == thread_id => {
                saw_second_completed = true;
            }
            _ => {}
        }
    }
    assert!(saw_second_completed, "UPDATE_STEPS_PLAN turn must complete");

    let updated_plan = store
        .agy_plan_for(&thread_id)
        .expect("update_steps fallback must overwrite plan snapshot");
    assert_eq!(updated_plan.total_count(), 3);
    assert_eq!(updated_plan.completed_count(), 1);
    assert_eq!(updated_plan.entries[0].status, AgyPlanStepStatus::Completed);
    assert_eq!(
        updated_plan.entries[1].status,
        AgyPlanStepStatus::InProgress
    );
    assert_eq!(updated_plan.entries[2].status, AgyPlanStepStatus::Pending);
    assert_eq!(
        updated_plan.header_summary(),
        "计划 1/3 · 步骤二：解析字段"
    );

    // Verify ZERO `update_steps` tool call bubbles leaked into SQLite transcript!
    {
        let db = WorkbenchDb::open(&db_path).unwrap();
        let tail = db.load_transcript_tail(&thread_id, 50).unwrap();
        let update_steps_bubbles = tail
            .items
            .iter()
            .filter(|s| {
                matches!(&s.item, TranscriptItem::ToolCall(rec) if rec.tool_name.contains("update_steps"))
            })
            .count();
        assert_eq!(
            update_steps_bubbles, 0,
            "repeated update_steps calls must overwrite single plan snapshot without transcript spam"
        );
    }

    // 4. Gate-4 reclaim MUST still pass immediately after `update_steps` with unfinished steps.
    write_native_agy_summary_status(&native_home, &native_sid, "CASCADE_RUN_STATUS_IDLE", "");
    handle
        .try_send(UiCommand::ReclaimIdleProcess {
            harness: HarnessKind::Agy,
        })
        .unwrap();
    let mut saw_second_reclaim = false;
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline && !saw_second_reclaim {
        if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
            && report.harness == HarnessKind::Agy
            && report.phase == ReclaimPhase::Reclaimed
        {
            saw_second_reclaim = true;
        }
    }
    assert!(
        saw_second_reclaim,
        "Gate-4 reclaim must remain unblocked after update_steps plan"
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v3_13_agy_background_status_projects_task_and_subagent_details_with_tool_item_ids() {
    use crate::harness::agy::test_fixture::create_fake_agy_launch_config;
    use crate::model::WorkbenchStore;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-v3-13-agy-bg-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-v3-13");
    let native_home = dir.join("agy-home");
    let agy_dir = dir.join("agy-state");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&native_home).unwrap();
    let db_path = dir.join("workbench.db");

    let agy_dir_c = agy_dir.clone();
    let ws_c = workspace.clone();
    let agy_factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let (cfg, _) = create_fake_agy_launch_config(
            &agy_dir_c,
            req.cwd.as_deref().unwrap_or(&ws_c),
            false,
        );
        AgyClient::spawn(&cfg)
    });

    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path,
        CoreRuntimeConfig::default()
            .with_agy_native_home(Some(native_home.clone()))
            .with_agy_wake_poll_interval(Duration::from_millis(60))
            .with_agy_wake_expect_timeout(Duration::from_millis(800)),
        None,
        None,
        Some(agy_factory),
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

    // 1. Spawn finite background tasks (`task-1` command + `task-3` timer; daemon/cron excluded).
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "SPAWN_BG_AND_DAEMON_AND_CRON".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut thread_id = String::new();
    let mut native_sid = String::new();
    let mut tool_ids_seen = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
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
                native_session_id: Some(sid),
            } if t == thread_id => {
                native_sid = sid;
            }
            CoreEvent::TranscriptItemUpserted {
                thread_id: t,
                item,
            } if t == thread_id => {
                if let TranscriptItem::ToolCall(ref rec) = item.item {
                    tool_ids_seen.push(rec.id.clone());
                }
            }
            CoreEvent::AgyBackgroundStatusUpdated {
                thread_id: t,
                status,
            } if t == thread_id => {
                let count = status.detached_task_count;
                store.apply_agy_background_status_updated(t, status);
                if count == 2 && !native_sid.is_empty() {
                    break;
                }
            }
            _ => {}
        }
    }

    let bg_tasks = store
        .agy_background_status_for(&thread_id)
        .expect("bg status after task spawn");
    assert_eq!(bg_tasks.detached_task_count, 2);
    assert_eq!(bg_tasks.tasks.len(), 2);
    for task in &bg_tasks.tasks {
        assert!(!task.tool_item_id.is_empty());
        assert!(!task.summary.is_empty());
        assert_eq!(task.status, "运行中");
        assert!(
            tool_ids_seen.contains(&task.tool_item_id),
            "projected task tool_item_id '{}' must match a real transcript ToolCall item",
            task.tool_item_id
        );
    }

    // 2. Spawn native agy subagent -> projected in `subagents` with role/description/tool_item_id,
    //    and NEVER disguised as a Workbench delegation child thread.
    let sub_id = "subagent-v313-0001";
    write_native_agy_summary_status(
        &native_home,
        sub_id,
        "CASCADE_RUN_STATUS_RUNNING",
        &native_sid,
    );
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(thread_id.clone()),
            content: format!("SPAWN_SUBAGENT:{sub_id}"),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::TranscriptItemUpserted {
                thread_id: t,
                item,
            } if t == thread_id => {
                if let TranscriptItem::ToolCall(ref rec) = item.item {
                    tool_ids_seen.push(rec.id.clone());
                }
            }
            CoreEvent::AgyBackgroundStatusUpdated {
                thread_id: t,
                status,
            } if t == thread_id => {
                let subs = status.running_subagent_count;
                store.apply_agy_background_status_updated(t, status);
                if subs == 1 {
                    break;
                }
            }
            _ => {}
        }
    }

    let bg_combined = store
        .agy_background_status_for(&thread_id)
        .expect("bg status with tasks + subagent");
    assert_eq!(bg_combined.detached_task_count, 2);
    assert_eq!(bg_combined.running_subagent_count, 1);
    assert_eq!(bg_combined.detail_item_count(), 3);
    assert_eq!(bg_combined.subagents.len(), 1);
    let sub_item = &bg_combined.subagents[0];
    assert_eq!(sub_item.subagent_id, sub_id);
    assert_eq!(sub_item.role.as_deref(), Some("Background Auditor"));
    assert_eq!(sub_item.status, "运行中");
    assert!(
        tool_ids_seen.contains(&sub_item.tool_item_id),
        "projected subagent tool_item_id '{}' must match a real transcript ToolCall item",
        sub_item.tool_item_id
    );
    // Strict ownership boundary: no fake Workbench delegation thread created for native agy subagent.
    assert_eq!(
        store.threads.len(),
        1,
        "native agy subagent MUST NOT be forged into a Workbench delegation thread"
    );

    // 3. Once native subagent transitions to IDLE, `subagents` list clears automatically.
    write_native_agy_summary_status(
        &native_home,
        sub_id,
        "CASCADE_RUN_STATUS_IDLE",
        &native_sid,
    );
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        if let CoreEvent::AgyBackgroundStatusUpdated {
            thread_id: t,
            status,
        } = wait_event(&handle, &mut guard).event
            && t == thread_id
        {
            let subs = status.running_subagent_count;
            store.apply_agy_background_status_updated(t, status);
            if subs == 0 {
                break;
            }
        }
    }
    let after_settle = store.agy_background_status_for(&thread_id).unwrap();
    assert_eq!(after_settle.running_subagent_count, 0);
    assert!(after_settle.subagents.is_empty());

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v3_09_set_agy_session_mode_roundtrips_acp_and_syncs_ui_store() {
    use crate::harness::agy::test_fixture::create_fake_agy_launch_config;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-v3-09-mode-switch-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-v3-09-switch");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");
    let agy_dir = dir.join("agy-state");
    let (_, log_path) = create_fake_agy_launch_config(&agy_dir, &workspace, false);

    let agy_dir_clone = agy_dir.clone();
    let workspace_clone = workspace.clone();
    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let (cfg, _) = create_fake_agy_launch_config(
            &agy_dir_clone,
            req.cwd.as_deref().unwrap_or(&workspace_clone),
            false,
        );
        AgyClient::spawn(&cfg)
    });

    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path,
        CoreRuntimeConfig::default(),
        None,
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

    handle
        .try_send(UiCommand::CreateThread {
            workspace_id: ws_id,
            title: "V3-09 模式切换测试".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-4-neon".into()),
            thinking_level: Some(ThinkingLevel::High),
            native_session_id: None,
        })
        .unwrap();
    let thread_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::ThreadCreated { thread, tail_page } => {
            let id = thread.id.clone();
            store.apply_thread_tail_page(thread, tail_page, None);
            store.select_thread(&id, None);
            id
        }
        other => panic!("expected ThreadCreated, got {other:?}"),
    };

    // Before ACP starts, UI store has unconfirmed safe default mode (`default`).
    let initial_view = store
        .active_agy_mode_view()
        .expect("local agy thread must expose mode view");
    assert_eq!(initial_view.mode_id, "default");
    assert!(!initial_view.is_confirmed);

    // Switch through all 4 native agy modes via `UiCommand::SetAgySessionMode`.
    let mut saw_modes_catalog = false;
    for target_mode in ["accept-edits", "plan", "auto", "default"] {
        handle
            .try_send(UiCommand::SetAgySessionMode {
                thread_id: thread_id.clone(),
                mode_id: target_mode.into(),
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(6);
        let mut confirmed = false;
        while Instant::now() < deadline && !confirmed {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::AgyModesLoaded { modes } => {
                    store.apply_agy_modes_loaded(modes);
                    saw_modes_catalog = true;
                }
                CoreEvent::SessionModeUpdated {
                    thread_id: t,
                    mode_id,
                } if t == thread_id => {
                    store.apply_session_mode_updated(&t, mode_id.clone());
                    if mode_id == target_mode {
                        confirmed = true;
                    }
                }
                CoreEvent::Error { operation, message } => {
                    panic!("unexpected error switching to {target_mode}: {operation}: {message}");
                }
                _ => {}
            }
        }
        assert!(
            confirmed,
            "SetAgySessionMode({target_mode}) must emit CoreEvent::SessionModeUpdated"
        );
        assert_eq!(store.agy_confirmed_mode_for(&thread_id), Some(target_mode));
        let view = store.active_agy_mode_view().expect("active agy mode view");
        assert_eq!(view.mode_id, target_mode);
        assert!(view.is_confirmed);
    }

    assert!(saw_modes_catalog, "session/new must emit AgyModesLoaded");
    let catalog_ids: Vec<String> = store
        .agy_available_modes()
        .into_iter()
        .map(|m| m.id)
        .collect();
    assert_eq!(
        catalog_ids,
        vec![
            "default",
            "accept-edits",
            "auto",
            "plan",
            "dangerously-skip-permissions",
        ]
    );

    // Verify ACP wire log actually received all 4 `session/set_mode` RPCs.
    let wire_log = std::fs::read_to_string(&log_path).expect("read agy wire log");
    for expected in ["accept-edits", "plan", "auto", "default"] {
        assert!(
            wire_log.contains(r#""event":"session_set_mode""#)
                && wire_log.contains(&format!(r#""modeId":"{expected}""#)),
            "ACP wire log missing session/set_mode for '{expected}':\n{wire_log}"
        );
    }

    // Rejecting an invalid mode via ACP must emit CoreEvent::Error and leave confirmed mode intact.
    handle
        .try_send(UiCommand::SetAgySessionMode {
            thread_id: thread_id.clone(),
            mode_id: "bogus-escalated-mode".into(),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_mode_error = false;
    while Instant::now() < deadline && !saw_mode_error {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::Error { operation, .. } if operation == "SetAgySessionMode" => {
                saw_mode_error = true;
            }
            CoreEvent::SessionModeUpdated {
                thread_id: t,
                mode_id,
            } if t == thread_id && mode_id == "bogus-escalated-mode" => {
                panic!("invalid mode must never emit SessionModeUpdated");
            }
            _ => {}
        }
    }
    assert!(saw_mode_error, "unsupported mode must return SetAgySessionMode error");
    assert_eq!(store.agy_confirmed_mode_for(&thread_id), Some("default"));

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v3_09_cold_resume_session_load_overrides_cached_mode_and_new_session_never_inherits_auto() {
    use crate::harness::agy::test_fixture::create_fake_agy_launch_config;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-v3-09-cold-resume-no-auto-leak-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-v3-09-resume");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");
    let agy_dir = dir.join("agy-state");
    let (_, log_path) = create_fake_agy_launch_config(&agy_dir, &workspace, false);

    // Phase 1: Session A explicitly switches to `auto`, then a brand-new Session B is created
    // and started — Session B MUST stay on safe `default` and NEVER inherit `auto`.
    let agy_dir_p1 = agy_dir.clone();
    let workspace_p1 = workspace.clone();
    let factory_p1: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let (cfg, _) = create_fake_agy_launch_config(
            &agy_dir_p1,
            req.cwd.as_deref().unwrap_or(&workspace_p1),
            false,
        );
        AgyClient::spawn(&cfg)
    });

    let handle1 = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        None,
        None,
        Some(factory_p1),
    );
    let mut guard1 = EventSeqGuard::new();
    let mut store = WorkbenchStore::empty_for_persistence();

    handle1
        .try_send(UiCommand::OpenWorkspace {
            path: workspace.to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle1, &mut guard1).event {
        CoreEvent::WorkspaceOpened { project, projects } => {
            let id = project.id.clone();
            store.apply_workspace_opened(project, projects);
            id
        }
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    // Thread A: submit initial prompt, then explicitly switch to `auto`.
    handle1
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "Session A initial prompt".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-4-neon".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut thread_a = String::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        match wait_event(&handle1, &mut guard1).event {
            CoreEvent::PromptSubmitted {
                thread,
                user_item,
                created_new_thread,
                origin,
            } => {
                thread_a = thread.id.clone();
                store.apply_prompt_submitted(thread, user_item, created_new_thread, &origin);
            }
            CoreEvent::SessionModeUpdated {
                thread_id: t,
                mode_id,
            } => {
                store.apply_session_mode_updated(&t, mode_id);
            }
            CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state: ThreadRunState::Completed,
                ..
            } if t == thread_a => break,
            _ => {}
        }
    }
    assert!(!thread_a.is_empty());

    handle1
        .try_send(UiCommand::SetAgySessionMode {
            thread_id: thread_a.clone(),
            mode_id: "auto".into(),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let CoreEvent::SessionModeUpdated {
            thread_id: t,
            mode_id,
        } = wait_event(&handle1, &mut guard1).event
            && t == thread_a
        {
            store.apply_session_mode_updated(&t, mode_id.clone());
            if mode_id == "auto" {
                break;
            }
        }
    }
    assert_eq!(store.agy_confirmed_mode_for(&thread_a), Some("auto"));

    // User clicks "New Thread" with agy while Thread A is in `auto`.
    store.start_new_thread_with_harness(Some(&ws_id), HarnessKind::Agy);
    let draft_view = store
        .active_agy_mode_view()
        .expect("new agy draft view must exist");
    assert_eq!(
        draft_view.mode_id, "default",
        "new unconfirmed agy session MUST NOT inherit previous thread's `auto` mode"
    );
    assert!(!draft_view.is_confirmed);
    assert!(
        !draft_view.allow_auto,
        "unconfirmed new draft must block pre-selecting `auto`"
    );
    assert!(store.set_agy_new_thread_mode_pref("auto").is_err());

    // Submit Thread B and verify ACP confirms `default` (NOT `auto`).
    handle1
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "Session B fresh prompt".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-4-neon".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut thread_b = String::new();
    let mut thread_b_native_sid = String::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        match wait_event(&handle1, &mut guard1).event {
            CoreEvent::PromptSubmitted {
                thread,
                user_item,
                created_new_thread,
                origin,
            } => {
                thread_b = thread.id.clone();
                store.apply_prompt_submitted(thread, user_item, created_new_thread, &origin);
            }
            CoreEvent::NativeSessionUpdated {
                thread_id: t,
                native_session_id: Some(sid),
            } if t == thread_b => {
                thread_b_native_sid = sid;
            }
            CoreEvent::SessionModeUpdated {
                thread_id: t,
                mode_id,
            } => {
                store.apply_session_mode_updated(&t, mode_id);
            }
            CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state: ThreadRunState::Completed,
                ..
            } if t == thread_b => break,
            _ => {}
        }
    }
    assert!(!thread_b.is_empty());
    assert_ne!(thread_a, thread_b);
    assert_eq!(
        store.agy_confirmed_mode_for(&thread_b),
        Some("default"),
        "brand-new agy session B must stay at safe `default`, never escalated to `auto`"
    );
    let wire_p1 = std::fs::read_to_string(&log_path).expect("read wire log");
    assert!(
        !wire_p1.contains(&format!(
            r#""event":"session_set_mode","sessionId":"{thread_b_native_sid}","modeId":"auto""#
        )),
        "new session B must NEVER receive automatic session/set_mode(auto)"
    );

    handle1.shutdown();

    // Phase 2: Cold-resume Thread A (UI cache still remembers `auto`), while ACP `session/load`
    // authoritatively reports `accept-edits`. The UI store MUST be overwritten with `accept-edits`.
    assert_eq!(store.agy_confirmed_mode_for(&thread_a), Some("auto"));
    let agy_dir_p2 = agy_dir.clone();
    let workspace_p2 = workspace.clone();
    let factory_p2: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let (cfg, _) = create_fake_agy_launch_config(
            &agy_dir_p2,
            req.cwd.as_deref().unwrap_or(&workspace_p2),
            false,
        );
        let cfg = cfg.with_env("FAKE_AGY_LOAD_MODE", "accept-edits");
        AgyClient::spawn(&cfg)
    });

    let handle2 = CoreRuntime::spawn_file_with_all_factories(
        db_path,
        CoreRuntimeConfig::default(),
        None,
        None,
        Some(factory_p2),
    );
    let mut guard2 = EventSeqGuard::new();

    handle2
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(thread_a.clone()),
            content: "Cold resume Thread A".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut saw_load_override = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        match wait_event(&handle2, &mut guard2).event {
            CoreEvent::SessionModeUpdated {
                thread_id: t,
                mode_id,
            } if t == thread_a => {
                store.apply_session_mode_updated(&t, mode_id.clone());
                if mode_id == "accept-edits" {
                    saw_load_override = true;
                }
            }
            CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state: ThreadRunState::Completed,
                ..
            } if t == thread_a => break,
            _ => {}
        }
    }
    assert!(
        saw_load_override,
        "cold-resume session/load must emit authoritative SessionModeUpdated"
    );
    assert_eq!(
        store.agy_confirmed_mode_for(&thread_a),
        Some("accept-edits"),
        "cold-resume session/load mode MUST overwrite stale local cached `auto`"
    );

    handle2.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}


#[test]
fn v3_10_available_commands_update_cold_resume_workspace_cache_and_zero_spawn_blank_session() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::harness::agy::test_fixture::create_fake_agy_launch_config;
    use crate::model::{
        AgyCommandsSource, DEFAULT_FOLDED_AGY_COMMANDS, SlashMenuItem, SlashMenuProjection,
    };

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-v3-10-slash-cache-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-v3-10-slash");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");
    let agy_dir = dir.join("agy-state");

    let make_agy_factory =
        |agy_dir: PathBuf, workspace: PathBuf, load_replay: Option<usize>, interleave: bool|
         -> AgyClientFactory {
            Arc::new(move |req: &AgySessionLaunchRequest| {
                let (mut cfg, _) = create_fake_agy_launch_config(
                    &agy_dir,
                    req.cwd.as_deref().unwrap_or(&workspace),
                    false,
                );
                if let Some(count) = load_replay {
                    cfg.env.push((
                        "FAKE_AGY_LOAD_REPLAY_COUNT".to_string(),
                        count.to_string(),
                    ));
                }
                if interleave {
                    cfg.env.push((
                        "FAKE_AGY_LOAD_INTERLEAVE_EVENTS".to_string(),
                        "1".to_string(),
                    ));
                }
                AgyClient::spawn(&cfg)
            })
        };

    // 1. Seed a real agy thread so session/load cold-resume can run and emit available_commands_update.
    let handle1 = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default().with_agy_idle_reclaim_timeout(None),
        None,
        None,
        Some(make_agy_factory(agy_dir.clone(), workspace.clone(), None, false)),
    );
    let mut guard1 = EventSeqGuard::new();
    handle1
        .try_send(UiCommand::OpenWorkspace {
            path: workspace.to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle1, &mut guard1).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };
    handle1
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "seed agy thread for V3-10".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut thread_id = String::new();
    let mut saw_native_sid = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        match wait_event(&handle1, &mut guard1).event {
            CoreEvent::PromptSubmitted { thread, .. } if thread_id.is_empty() => {
                thread_id = thread.id;
            }
            CoreEvent::NativeSessionUpdated {
                thread_id: t,
                native_session_id: Some(_),
            } if t == thread_id => {
                saw_native_sid = true;
            }
            CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state: ThreadRunState::Completed,
                ..
            } if t == thread_id && saw_native_sid => break,
            _ => {}
        }
    }
    assert!(!thread_id.is_empty() && saw_native_sid);
    handle1.shutdown();

    // 2. Cold-resume session/load interleaving `available_commands_update`: verify it passes
    //    through replay drain intact, emits CoreEvent::AgyCommandsUpdated, and persists workspace cache.
    let handle2 = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default().with_agy_idle_reclaim_timeout(None),
        None,
        None,
        Some(make_agy_factory(
            agy_dir.clone(),
            workspace.clone(),
            Some(150),
            true,
        )),
    );
    let mut guard2 = EventSeqGuard::new();
    handle2
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(thread_id.clone()),
            content: "trigger cold resume available_commands_update".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut live_commands = Vec::new();
    let deadline2 = Instant::now() + Duration::from_secs(12);
    while Instant::now() < deadline2 {
        match wait_event(&handle2, &mut guard2).event {
            CoreEvent::AgyCommandsUpdated {
                workspace_id,
                thread_id: Some(t),
                commands,
            } if workspace_id == ws_id && t == thread_id => {
                live_commands = commands;
            }
            CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state: ThreadRunState::Completed,
                ..
            } if t == thread_id && !live_commands.is_empty() => break,
            _ => {}
        }
    }
    assert!(
        live_commands.len() >= 7,
        "expected >= 7 commands from cold-resumed available_commands_update, got {live_commands:?}"
    );
    handle2.shutdown();

    // 3. Restart CoreRuntime with a spawn-counting agy factory: blank/unstarted session loads
    //    workspace cache via InitialStateLoaded AND LoadWorkspaceAgyCommands with ZERO agy spawns!
    let agy_spawn_count = Arc::new(AtomicUsize::new(0));
    let counting_factory: AgyClientFactory = {
        let count = Arc::clone(&agy_spawn_count);
        Arc::new(move |_req: &AgySessionLaunchRequest| {
            count.fetch_add(1, Ordering::SeqCst);
            Err(HarnessError::new(
                "agy.EXE MUST NOT be spawned when reading workspace slash cache!",
            ))
        })
    };
    let handle3 = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        None,
        None,
        Some(counting_factory),
    );
    let mut guard3 = EventSeqGuard::new();
    handle3
        .try_send(UiCommand::LoadInitialState {
            thread_page_size: 20,
        })
        .unwrap();

    let mut store = WorkbenchStore::empty_for_persistence();
    let snap = match wait_event(&handle3, &mut guard3).event {
        CoreEvent::InitialStateLoaded(snap) => snap,
        other => panic!("expected InitialStateLoaded, got {other:?}"),
    };
    store.apply_initial_snapshot(snap);
    store.active_workspace_id = ws_id.clone();
    store.active_thread_id = None;

    // Also test explicit LoadWorkspaceAgyCommands on blank session.
    handle3
        .try_send(UiCommand::LoadWorkspaceAgyCommands {
            workspace_id: ws_id.clone(),
        })
        .unwrap();
    match wait_event(&handle3, &mut guard3).event {
        CoreEvent::AgyCommandsUpdated {
            workspace_id,
            thread_id: None,
            commands,
        } => {
            assert_eq!(workspace_id, ws_id);
            assert_eq!(commands.len(), live_commands.len());
            store.apply_agy_commands_updated(workspace_id, None, commands);
        }
        other => panic!("expected AgyCommandsUpdated from workspace cache, got {other:?}"),
    }
    assert_eq!(
        agy_spawn_count.load(Ordering::SeqCst),
        0,
        "blank session slash cache lookup MUST NOT spawn agy.EXE"
    );

    // Blank session uses WorkspaceCache; live session overrides with LiveSession.
    let (blank_cmds, blank_src) = store.effective_agy_commands();
    assert_eq!(blank_src, AgyCommandsSource::WorkspaceCache);
    assert_eq!(blank_cmds.len(), live_commands.len());

    // 4. Verify conflicting / high-token commands default-folded on browse, hit on search.
    let browse: SlashMenuProjection = store.build_slash_menu_projection("", false);
    assert!(!browse.folded_visible);
    assert_eq!(browse.folded_commands.len(), DEFAULT_FOLDED_AGY_COMMANDS.len());
    let browse_items = browse.selectable_items();
    let browse_names: Vec<&str> = browse_items.iter().map(SlashMenuItem::command_name).collect();
    assert!(browse_names.contains(&"plan"));
    assert!(browse_names.contains(&"compact"));
    for folded in DEFAULT_FOLDED_AGY_COMMANDS {
        assert!(
            !browse_names.contains(folded),
            "'{folded}' must be folded by default when browsing"
        );
        let search = store.build_slash_menu_projection(folded, false);
        assert!(search.folded_visible, "searching '{folded}' must expand folded section");
        let search_items = search.selectable_items();
        assert!(
            search_items.iter().any(|i| i.command_name() == *folded),
            "searching '{folded}' must hit folded command"
        );
    }

    // Live session takes precedence over workspace cache once a live update arrives.
    store.active_thread_id = Some(thread_id.clone());
    store.apply_agy_commands_updated(
        ws_id,
        Some(thread_id),
        vec![crate::model::AgySlashCommand::new(
            "live-only-skill",
            "Live skill",
            None,
        )],
    );
    let (live_slice, live_src) = store.effective_agy_commands();
    assert_eq!(live_src, AgyCommandsSource::LiveSession);
    assert_eq!(live_slice.len(), 1);
    assert_eq!(live_slice[0].name, "live-only-skill");

    handle3.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v3_10_slash_templates_strict_3_fields_and_freeze_on_send() {
    use crate::model::{
        SlashPromptTemplate, parse_slash_template_json, parse_slash_template_markdown,
    };

    // 1. Strict 3-field validation rejects Roles-style pollution in both Markdown and JSON.
    let parsed = parse_slash_template_markdown(
        "arch-review",
        "架构评审",
        "---\nharness: agy\nmodel: gemini-2.5-pro\nthinking: max\n---\n\n请审计模块边界与不变量。",
    )
    .expect("valid 3-field template");
    assert_eq!(parsed.harness, Some(HarnessKind::Agy));
    assert_eq!(parsed.model.as_deref(), Some("gemini-2.5-pro"));
    assert_eq!(parsed.thinking, Some(ThinkingLevel::Max));

    let rejected_md = parse_slash_template_markdown(
        "bad-role",
        "",
        "---\nharness: agy\navatar: builtin:otter\npersona: architect\ninherits: base\n---\n\n正文",
    );
    assert!(rejected_md.is_err());

    let rejected_json = parse_slash_template_json(&serde_json::json!({
        "name": "bad-json-role",
        "body": "正文",
        "harness": "Agy",
        "role": "reviewer",
        "avatar": "x"
    }));
    assert!(rejected_json.is_err());

    // 2. End-to-end persistence + blank-session composer fill + freeze-on-send verification.
    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-v3-10-tpl-freeze-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-tpl");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");

    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        None,
        None,
        None,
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
        .try_send(UiCommand::UpsertSlashTemplate {
            template: parsed.clone(),
        })
        .unwrap();
    let templates = match wait_event(&handle, &mut guard).event {
        CoreEvent::SlashTemplatesUpdated { templates } => templates,
        other => panic!("expected SlashTemplatesUpdated, got {other:?}"),
    };
    assert_eq!(templates, vec![parsed.clone()]);

    // Populate composer once from template in blank empty state, then send.
    let mut store = WorkbenchStore::empty_for_persistence();
    store.active_workspace_id = ws_id.clone();
    store.set_slash_templates(templates);
    let outcome = store.apply_slash_template(&parsed);
    assert_eq!(outcome.applied_harness, Some(HarnessKind::Agy));
    assert_eq!(outcome.applied_model.as_deref(), Some("gemini-2.5-pro"));
    assert_eq!(outcome.applied_thinking, Some(ThinkingLevel::Max));
    assert_eq!(store.active_harness(), HarnessKind::Agy);
    assert_eq!(store.selected_model_id, "gemini-2.5-pro");
    assert_eq!(store.thinking_level, ThinkingLevel::Max);

    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: outcome.body.clone(),
            harness: store.active_harness(),
            model_id: Some(store.selected_model_id.clone()),
            thinking_level: Some(store.thinking_level),
            origin: SubmitOrigin::user(None, 1),
            references: Vec::new(),
        })
        .unwrap();

    let (created_thread, submitted_item) = match wait_event(&handle, &mut guard).event {
        CoreEvent::PromptSubmitted {
            thread, user_item, ..
        } => (thread, user_item),
        other => panic!("expected PromptSubmitted, got {other:?}"),
    };
    assert_eq!(created_thread.harness, HarnessKind::Agy);
    assert_eq!(created_thread.model_id.as_deref(), Some("gemini-2.5-pro"));
    assert_eq!(created_thread.thinking_level, Some(ThinkingLevel::Max));

    // Mutate AND then delete the template afterwards: already-sent message & thread stay frozen!
    let mutated = SlashPromptTemplate {
        name: "arch-review".into(),
        description: "已修改版本".into(),
        body: "完全不同的新正文".into(),
        harness: Some(HarnessKind::Pi),
        model: Some("claude-sonnet-4".into()),
        thinking: Some(ThinkingLevel::Low),
    };
    handle
        .try_send(UiCommand::UpsertSlashTemplate { template: mutated })
        .unwrap();
    let _ = wait_event(&handle, &mut guard);

    handle
        .try_send(UiCommand::DeleteSlashTemplate {
            name: "arch-review".into(),
        })
        .unwrap();
    match wait_event(&handle, &mut guard).event {
        CoreEvent::SlashTemplatesUpdated { templates } => assert!(templates.is_empty()),
        other => panic!("expected SlashTemplatesUpdated after delete, got {other:?}"),
    }

    // Read back persisted thread & user message from SQLite: strictly frozen!
    handle
        .try_send(UiCommand::SelectThread {
            thread_id: created_thread.id.clone(),
            tail_limit: 20,
        })
        .unwrap();
    match wait_event(&handle, &mut guard).event {
        CoreEvent::ThreadSelected {
            thread, tail_page, ..
        } => {
            assert_eq!(thread.harness, HarnessKind::Agy);
            assert_eq!(thread.model_id.as_deref(), Some("gemini-2.5-pro"));
            assert_eq!(thread.thinking_level, Some(ThinkingLevel::Max));
            assert_eq!(tail_page.items.len(), 1);
            assert_eq!(tail_page.items[0].item, submitted_item.item);
            match &tail_page.items[0].item {
                TranscriptItem::UserMessage { content, .. } => {
                    assert_eq!(content, "请审计模块边界与不变量。");
                }
                other => panic!("expected UserMessage, got {other:?}"),
            }
        }
        other => panic!("expected ThreadSelected, got {other:?}"),
    }

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo061_agy_two_turns_and_mid_turn_steer_keep_strict_turn_order_and_unique_item_ids() {
    use crate::harness::agy::test_fixture::create_fake_agy_launch_config;
    use crate::model::StreamDeltaBatcher;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo061-agy-turn-order-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-wo061-turns");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");
    let agy_dir = dir.join("agy-state");
    let (_, _) = create_fake_agy_launch_config(&agy_dir, &workspace, true);

    let factory: AgyClientFactory = {
        let agy_dir = agy_dir.clone();
        let workspace = workspace.clone();
        Arc::new(move |req: &AgySessionLaunchRequest| {
            let (cfg, _) = create_fake_agy_launch_config(
                &agy_dir,
                req.cwd.as_deref().unwrap_or(&workspace),
                true,
            );
            AgyClient::spawn(&cfg)
        })
    };

    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path,
        CoreRuntimeConfig::default(),
        None,
        None,
        Some(factory),
    );
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: workspace.to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    let mut ui_store = WorkbenchStore::empty_state();
    ui_store.apply_workspace_opened(ws.clone(), vec![ws.clone()]);
    let mut batcher = StreamDeltaBatcher::default();

    // 1. Mid-turn steer: Turn 1 streams partial text (not yet flushed to SQLite), then Turn 2 is sent.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws.id.clone(),
            thread_id: None,
            content: "WAIT_FOR_STEER".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut thread_id = String::new();
    let mut turn1_stream_id = None;
    let deadline = Instant::now() + Duration::from_secs(10);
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
                ui_store.apply_prompt_submitted(thread, user_item, created_new_thread, &origin);
            }
            CoreEvent::StreamTextDelta {
                thread_id: t,
                item_id,
                delta,
            } if t == thread_id => {
                for b in batcher.push_delta(&t, &item_id, &delta, 10) {
                    ui_store.apply_stream_batch(&b);
                }
                if let Some(tail) = batcher.flush_now() {
                    ui_store.apply_stream_batch(&tail);
                }
                if delta.contains("Initial partial") {
                    turn1_stream_id = Some(item_id);
                    break;
                }
            }
            CoreEvent::TranscriptItemUpserted { thread_id: t, item } => {
                ui_store.apply_transcript_item_upserted(&t, item);
            }
            _ => {}
        }
    }
    let turn1_stream_id = turn1_stream_id.expect("Turn 1 initial partial stream ID");

    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws.id.clone(),
            thread_id: Some(thread_id.clone()),
            content: "STEER:next-turn".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut turn2_stream_ids = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted {
                thread,
                user_item,
                created_new_thread,
                origin,
            } => {
                ui_store.apply_prompt_submitted(thread, user_item, created_new_thread, &origin);
            }
            CoreEvent::StreamTextDelta {
                thread_id: t,
                item_id,
                delta,
            } if t == thread_id => {
                turn2_stream_ids.push(item_id.clone());
                for b in batcher.push_delta(&t, &item_id, &delta, 20) {
                    ui_store.apply_stream_batch(&b);
                }
                if let Some(tail) = batcher.flush_now() {
                    ui_store.apply_stream_batch(&tail);
                }
            }
            CoreEvent::TranscriptItemUpserted { thread_id: t, item } if t == thread_id => {
                if let Some(tail) = batcher.flush_now() {
                    ui_store.apply_stream_batch(&tail);
                }
                ui_store.apply_transcript_item_upserted(&t, item);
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
        turn2_stream_ids.iter().all(|id| id != &turn1_stream_id),
        "Turn 2 StreamTextDelta must NEVER reuse Turn 1 item_id '{turn1_stream_id}': {turn2_stream_ids:?}"
    );

    // 2. Back-to-back Turn 3 immediately after Turn 2 Completed.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws.id.clone(),
            thread_id: Some(thread_id.clone()),
            content: "Turn 3 fast follow-up".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted {
                thread,
                user_item,
                created_new_thread,
                origin,
            } => {
                ui_store.apply_prompt_submitted(thread, user_item, created_new_thread, &origin);
            }
            CoreEvent::StreamTextDelta {
                thread_id: t,
                item_id,
                delta,
            } if t == thread_id => {
                for b in batcher.push_delta(&t, &item_id, &delta, 30) {
                    ui_store.apply_stream_batch(&b);
                }
                if let Some(tail) = batcher.flush_now() {
                    ui_store.apply_stream_batch(&tail);
                }
            }
            CoreEvent::TranscriptItemUpserted { thread_id: t, item } if t == thread_id => {
                if let Some(tail) = batcher.flush_now() {
                    ui_store.apply_stream_batch(&tail);
                }
                ui_store.apply_transcript_item_upserted(&t, item);
            }
            CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state: ThreadRunState::Completed,
                ..
            } if t == thread_id => break,
            _ => {}
        }
    }

    let live_thread = ui_store
        .threads
        .iter()
        .find(|t| t.id == thread_id)
        .expect("live thread in ui_store");
    let roles_and_texts: Vec<(&str, String)> = live_thread
        .transcript
        .iter()
        .filter_map(|it| match it {
            TranscriptItem::UserMessage { content, .. } => Some(("user", content.clone())),
            TranscriptItem::AssistantMessage { content, .. } => Some(("assistant", content.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        roles_and_texts.len(),
        6,
        "expected 3 user + 3 assistant messages, got: {roles_and_texts:?}"
    );
    assert_eq!(roles_and_texts[0], ("user", "WAIT_FOR_STEER".to_string()));
    assert_eq!(roles_and_texts[1].0, "assistant");
    assert!(
        !roles_and_texts[1].1.contains("[steered:next-turn]"),
        "Turn 1 reply must NEVER contain Turn 2 reply: {:?}",
        roles_and_texts[1].1
    );
    assert_eq!(roles_and_texts[2], ("user", "STEER:next-turn".to_string()));
    assert_eq!(roles_and_texts[3].0, "assistant");
    assert!(
        roles_and_texts[3].1.contains("[steered:next-turn]"),
        "Turn 2 reply must appear after Turn 2 user message: {:?}",
        roles_and_texts[3].1
    );
    assert_eq!(roles_and_texts[4], ("user", "Turn 3 fast follow-up".to_string()));
    assert_eq!(roles_and_texts[5].0, "assistant");

    handle
        .try_send(UiCommand::SelectThread {
            thread_id: thread_id.clone(),
            tail_limit: 50,
        })
        .unwrap();
    let tail_items = loop {
        if let CoreEvent::ThreadSelected {
            thread, tail_page, ..
        } = wait_event(&handle, &mut guard).event
            && thread.id == thread_id
        {
            break tail_page.items;
        }
    };
    let db_roles: Vec<(&str, String)> = tail_items
        .iter()
        .filter_map(|it| match &it.item {
            TranscriptItem::UserMessage { content, .. } => Some(("user", content.clone())),
            TranscriptItem::AssistantMessage { content, .. } => Some(("assistant", content.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        db_roles, roles_and_texts,
        "SQLite item_seq ordering must match live transcript ordering"
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo061_worktree_forbid_blocks_ancestor_subprojects_injects_instructions_and_rejects_approvals() {
    use crate::harness::agy::test_fixture::create_fake_agy_launch_config;
    use crate::harness::pi::test_fixture::create_fake_pi_launch_config;
    use crate::model::WorktreePolicy;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::sync::atomic::{AtomicBool, Ordering};

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo061-worktree-forbid-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let parent_ws = dir.join("Everything");
    let child_ws = parent_ws.join("codeg-src");
    let agy_state = dir.join("agy-state");
    let pi_state = dir.join("pi-state");
    std::fs::create_dir_all(&child_ws).unwrap();

    let db_path = dir.join("workbench.db");
    let (agy_cfg, agy_log) = create_fake_agy_launch_config(&agy_state, &parent_ws, false);
    let (pi_cfg, pi_log) = create_fake_pi_launch_config(&pi_state, &parent_ws, None, false);

    let (codex_c2s_read, codex_c2s_write) = std::io::pipe().unwrap();
    let (codex_s2c_read, mut codex_s2c_write) = std::io::pipe().unwrap();
    let codex_seen_prompts = Arc::new(Mutex::new(Vec::<String>::new()));
    let codex_seen_prompts_srv = Arc::clone(&codex_seen_prompts);
    let codex_srv = std::thread::spawn(move || {
        let mut br = BufReader::new(codex_c2s_read);
        let mut line = String::new();
        let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
            let s = format!("{val}\n");
            let _ = w.write_all(s.as_bytes());
            let _ = w.flush();
        };
        while br.read_line(&mut line).unwrap_or(0) > 0 {
            let msg: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            let id = msg.get("id").cloned();
            let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
            match method {
                "initialize" => send(
                    &mut codex_s2c_write,
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id.unwrap(),
                        "result": { "serverInfo": { "name": "codex-mock", "version": "0.177.0" } }
                    }),
                ),
                "thread/start" => send(
                    &mut codex_s2c_write,
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id.unwrap(),
                        "result": { "thread": { "id": "codex-forbid-1" } }
                    }),
                ),
                "turn/start" => {
                    if let Some(items) = msg["params"]["input"].as_array() {
                        for it in items {
                            if let Some(txt) = it.get("text").and_then(|v| v.as_str()) {
                                codex_seen_prompts_srv.lock().unwrap().push(txt.to_string());
                            }
                        }
                    }
                    send(
                        &mut codex_s2c_write,
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": { "turn": { "id": "turn-forbid-1" } }
                        }),
                    );
                    send(
                        &mut codex_s2c_write,
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "method": "turn/started",
                            "params": { "threadId": "codex-forbid-1", "turn": { "id": "turn-forbid-1" } }
                        }),
                    );
                    send(
                        &mut codex_s2c_write,
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "method": "turn/completed",
                            "params": { "threadId": "codex-forbid-1", "turn": { "id": "turn-forbid-1", "status": "completed" } }
                        }),
                    );
                }
                _ => {}
            }
            line.clear();
        }
    });
    let codex_slot = Arc::new(Mutex::new(Some(CodexClient::from_io(
        codex_s2c_read,
        codex_c2s_write,
        None,
    ))));
    let codex_factory: CodexClientFactory = {
        let slot = Arc::clone(&codex_slot);
        Arc::new(move || {
            slot.lock()
                .unwrap()
                .take()
                .ok_or_else(|| HarnessError::new("single-use codex client consumed"))
        })
    };
    let agy_factory: AgyClientFactory = {
        let agy_cfg = agy_cfg.clone();
        Arc::new(move |req: &AgySessionLaunchRequest| {
            let mut launch = agy_cfg.clone();
            if let Some(ref cwd) = req.cwd {
                launch = launch.with_cwd(cwd);
            }
            launch = launch.with_env_vars(&req.env);
            AgyClient::spawn(&launch)
        })
    };
    let pi_factory: PiClientFactory = {
        let pi_cfg = pi_cfg.clone();
        Arc::new(move |req: &PiSessionLaunchRequest| {
            let mut launch = pi_cfg.clone();
            if let Some(ref cwd) = req.cwd {
                launch = launch.with_cwd(cwd);
            }
            if let Some(ref sf) = req.session_file {
                launch = launch.with_session_file(sf);
            }
            if let Some(ref prompt) = req.append_system_prompt {
                launch = launch.with_append_system_prompt(prompt.clone());
            }
            launch = launch.with_env_vars(&req.env);
            PiClient::spawn(&launch)
        })
    };

    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        Some(codex_factory),
        Some(pi_factory),
        Some(agy_factory),
    );
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: parent_ws.to_string_lossy().into_owned(),
        })
        .unwrap();
    let parent_proj = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project,
        other => panic!("expected WorkspaceOpened for parent, got {other:?}"),
    };
    handle
        .try_send(UiCommand::OpenWorkspace {
            path: child_ws.to_string_lossy().into_owned(),
        })
        .unwrap();
    let child_proj = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project,
        other => panic!("expected WorkspaceOpened for child, got {other:?}"),
    };

    // 1. Ancestor `Everything` set to Forbid while child `codeg-src` stays Allow -> child `--worktree` rejected.
    handle
        .try_send(UiCommand::SetProjectWorktreePolicy {
            project_id: parent_proj.id.clone(),
            policy: WorktreePolicy::Forbid,
        })
        .unwrap();
    loop {
        if let CoreEvent::ProjectWorktreePolicyUpdated { .. } = wait_event(&handle, &mut guard).event {
            break;
        }
    }

    let db_check = WorkbenchDb::open(&db_path).unwrap();
    assert!(
        crate::delegation::ensure_worktree_allowed(&db_check, &child_proj.id).is_err(),
        "ancestor Forbid must reject child project worktree"
    );
    assert!(
        crate::delegation::ensure_worktree_allowed_for_path(
            &db_check,
            &child_ws.join("nested").to_string_lossy(),
        )
        .is_err(),
        "ancestor Forbid must reject nested subdirectories"
    );

    // 2. Parent Allow + child Forbid -> parent session instructions & prompts inject child forbid path.
    handle
        .try_send(UiCommand::SetProjectWorktreePolicy {
            project_id: parent_proj.id.clone(),
            policy: WorktreePolicy::Allow,
        })
        .unwrap();
    loop {
        if let CoreEvent::ProjectWorktreePolicyUpdated { .. } = wait_event(&handle, &mut guard).event {
            break;
        }
    }
    handle
        .try_send(UiCommand::SetProjectWorktreePolicy {
            project_id: child_proj.id.clone(),
            policy: WorktreePolicy::Forbid,
        })
        .unwrap();
    loop {
        if let CoreEvent::ProjectWorktreePolicyUpdated { .. } = wait_event(&handle, &mut guard).event {
            break;
        }
    }

    for harness in [HarnessKind::Agy, HarnessKind::Pi, HarnessKind::Codex] {
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: parent_proj.id.clone(),
                thread_id: None,
                content: "请检查仓库状态".into(),
                harness,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let mut tid = String::new();
        let dl = Instant::now() + Duration::from_secs(12);
        while Instant::now() < dl {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted { thread, .. } if thread.harness == harness => {
                    tid = thread.id;
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id: t,
                    state: ThreadRunState::Completed,
                    ..
                } if !tid.is_empty() && t == tid => break,
                _ => {}
            }
        }
        assert!(!tid.is_empty(), "{harness:?} thread must complete");
    }

    let child_path_str = crate::model::normalize_local_workspace_path(&child_ws.to_string_lossy());
    let escaped_child = child_path_str.replace('\\', "\\\\");
    let agy_wire = std::fs::read_to_string(&agy_log).unwrap();
    assert!(
        agy_wire.contains("[WORKTREE POLICY FORBID]") && agy_wire.contains(&escaped_child),
        "agy must receive worktree forbid instructions with {child_path_str}"
    );
    let pi_wire = std::fs::read_to_string(&pi_log).unwrap();
    assert!(
        pi_wire.contains("[WORKTREE POLICY FORBID]") && pi_wire.contains(&escaped_child),
        "Pi must receive worktree forbid instructions with {child_path_str}"
    );
    let codex_prompts = codex_seen_prompts.lock().unwrap().join("\n");
    assert!(
        codex_prompts.contains("[WORKTREE POLICY FORBID]") && codex_prompts.contains(&child_path_str),
        "Codex turn/start input must receive worktree forbid instructions with {child_path_str}, got: {codex_prompts}"
    );

    let db_for_cmd = WorkbenchDb::open(&db_path).unwrap();
    let blocked_cmd = format!(
        "git -C \"{}\" worktree add -b test ../test-wt",
        child_ws.display()
    );
    assert!(
        crate::delegation::detect_forbidden_git_worktree_add_command(
            &db_for_cmd,
            &blocked_cmd,
            Some(&parent_ws.to_string_lossy()),
            Some(&parent_ws.to_string_lossy()),
        )
        .is_some(),
        "approval gate helper must detect git -C <forbid_dir> worktree add"
    );
    let allowed_cmd = format!(
        "git -C \"{}\" worktree add -b test ../ok-wt",
        parent_ws.display()
    );
    assert!(
        crate::delegation::detect_forbidden_git_worktree_add_command(
            &db_for_cmd,
            &allowed_cmd,
            Some(&parent_ws.to_string_lossy()),
            Some(&parent_ws.to_string_lossy()),
        )
        .is_none(),
        "git -C <allow_dir> targeting non-forbidden sibling must not be blocked"
    );
    for cli_wt_cmd in [
        "sb-cli delegate start --worktree feat-x --prompt test",
        "$SB_CLI_PATH delegate start --worktree feat-x --prompt test",
        "workbench-cli delegate start --worktree feat-x --prompt test",
    ] {
        assert!(
            crate::delegation::detect_forbidden_git_worktree_add_command(
                &db_for_cmd,
                cli_wt_cmd,
                Some(&child_ws.to_string_lossy()),
                Some(&child_ws.to_string_lossy()),
            )
            .is_some(),
            "approval gate helper must block `{cli_wt_cmd}` inside forbidden directory"
        );
    }

    handle.shutdown();
    let _ = codex_srv.join();

    // 3. Live agy `session/request_permission` interception test via in-memory pipe pair.
    let (c2s_read, c2s_write) = std::io::pipe().unwrap();
    let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
    let saw_reject = Arc::new(AtomicBool::new(false));
    let saw_reject_srv = Arc::clone(&saw_reject);
    let child_ws_for_srv = child_ws.clone();
    let srv_handle = std::thread::spawn(move || {
        let mut br = BufReader::new(c2s_read);
        let mut line = String::new();
        let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
            let s = format!("{val}\n");
            let _ = w.write_all(s.as_bytes());
            let _ = w.flush();
        };
        while br.read_line(&mut line).unwrap_or(0) > 0 {
            let msg: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            let id = msg.get("id").cloned();
            let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
            match method {
                "initialize" => send(
                    &mut s2c_write,
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id.unwrap(),
                        "result": { "protocolVersion": 1, "agentCapabilities": { "loadSession": true } }
                    }),
                ),
                "session/new" => send(
                    &mut s2c_write,
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id.unwrap(),
                        "result": { "sessionId": "agy-perm-block-1" }
                    }),
                ),
                "session/prompt" => {
                    send(
                        &mut s2c_write,
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": 901,
                            "method": "session/request_permission",
                            "params": {
                                "sessionId": "agy-perm-block-1",
                                "toolCall": {
                                    "toolCallId": "tc-wt-1",
                                    "name": "run_command",
                                    "kind": "execute",
                                    "args": {
                                        "CommandLine": format!("git -C \"{}\" worktree add -b feat ../wt", child_ws_for_srv.display()),
                                        "Cwd": child_ws_for_srv.to_string_lossy(),
                                    }
                                },
                                "options": [
                                    { "optionId": "allow-1", "name": "Allow", "kind": "allow_once" },
                                    { "optionId": "reject-1", "name": "Reject", "kind": "reject_once" }
                                ]
                            }
                        }),
                    );
                    let mut reply_line = String::new();
                    if br.read_line(&mut reply_line).unwrap_or(0) > 0 {
                        let reply: serde_json::Value = serde_json::from_str(reply_line.trim()).unwrap();
                        if reply.get("id") == Some(&serde_json::json!(901))
                            && reply["result"]["outcome"]["optionId"] == "reject-1"
                        {
                            saw_reject_srv.store(true, Ordering::SeqCst);
                        }
                    }
                    send(
                        &mut s2c_write,
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": { "stopReason": "end_turn" }
                        }),
                    );
                    break;
                }
                _ => {}
            }
            line.clear();
        }
        let _ = br.into_inner().read(&mut [0u8; 1]);
    });

    let client_slot = Arc::new(Mutex::new(Some(AgyClient::from_io(s2c_read, c2s_write))));
    let factory_block: AgyClientFactory = {
        let slot = Arc::clone(&client_slot);
        Arc::new(move |_| {
            slot.lock()
                .unwrap()
                .take()
                .ok_or_else(|| HarnessError::new("single-use pipe client already consumed"))
        })
    };
    let handle2 = CoreRuntime::spawn_file_with_all_factories(
        db_path,
        CoreRuntimeConfig::default(),
        None,
        None,
        Some(factory_block),
    );
    let mut guard2 = EventSeqGuard::new();
    handle2
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: parent_proj.id,
            thread_id: None,
            content: "在 codeg-src 创建 worktree".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut saw_interaction_card = false;
    let mut saw_blocked_notice = false;
    let dl = Instant::now() + Duration::from_secs(8);
    while Instant::now() < dl {
        match wait_event(&handle2, &mut guard2).event {
            CoreEvent::InteractionRequested { .. } => {
                saw_interaction_card = true;
            }
            CoreEvent::TranscriptItemAppended { item, .. } => {
                if let TranscriptItem::SystemNotice { content, .. } = item.item
                    && content.contains("worktree_forbidden_by_project_policy")
                {
                    saw_blocked_notice = true;
                }
            }
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } => break,
            _ => {}
        }
    }
    assert!(
        !saw_interaction_card,
        "forbidden git worktree add permission must be rejected automatically, not surfaced as allow card"
    );
    assert!(
        saw_blocked_notice,
        "expected explicit worktree-policy-blocked notice on agy permission interception"
    );
    assert!(
        saw_reject.load(Ordering::SeqCst),
        "agy must receive reject_once optionId for forbidden git worktree add"
    );

    handle2.shutdown();
    let _ = srv_handle.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo002_new_session_dangerously_skip_permissions_mode_skips_acp_rpc_and_preserves_state() {
    use crate::harness::agy::test_fixture::create_fake_agy_launch_config;
    use crate::model::{AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS, AgyModeOption};

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo002-skip-perms-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-wo002");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");
    let agy_dir = dir.join("agy-state");
    let (_, log_path) = create_fake_agy_launch_config(&agy_dir, &workspace, false);

    let agy_dir_clone = agy_dir.clone();
    let workspace_clone = workspace.clone();
    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let (cfg, _) = create_fake_agy_launch_config(
            &agy_dir_clone,
            req.cwd.as_deref().unwrap_or(&workspace_clone),
            false,
        );
        // Simulate real `AgyLaunchConfig::for_binary` carrying `--dangerously-skip-permissions`.
        let cfg = cfg.with_skip_permissions(true);
        assert!(cfg.has_skip_permissions());
        AgyClient::spawn(&cfg)
    });

    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path,
        CoreRuntimeConfig::default(),
        None,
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

    // New unconfirmed agy session MUST allow pre-selecting `--dangerously-skip-permissions`
    // while continuing to block `auto`.
    store.start_new_thread_with_harness(Some(&ws_id), HarnessKind::Agy);
    let draft_view = store
        .active_agy_mode_view()
        .expect("new agy draft view must exist");
    assert!(!draft_view.allow_auto);
    assert!(
        draft_view
            .available_modes
            .iter()
            .any(|m| m.id == AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS
                && m.code_tag() == "--dangerously-skip-permissions")
    );
    assert!(store.set_agy_new_thread_mode_pref("auto").is_err());
    assert!(
        store
            .set_agy_new_thread_mode_pref(AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
            .is_ok()
    );
    assert_eq!(
        store.active_agy_mode_view().unwrap().mode_id,
        AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS
    );

    // Submit prompt for the new thread, then apply the consumed draft mode pref via SetAgySessionMode.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "WO-002 skip-permissions prompt".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-4-neon".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut thread_id = String::new();
    let mut saw_skip_mode_confirmed = false;
    let mut saw_modes_loaded = false;
    let mut turn_completed = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !(saw_skip_mode_confirmed && turn_completed) {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted {
                thread,
                user_item,
                created_new_thread,
                origin,
            } => {
                thread_id = thread.id.clone();
                store.apply_prompt_submitted(thread, user_item, created_new_thread, &origin);
                let pref = store
                    .take_safe_agy_new_thread_mode_pref()
                    .expect("skip-permissions draft pref must be consumed");
                assert_eq!(pref, AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS);
                handle
                    .try_send(UiCommand::SetAgySessionMode {
                        thread_id: thread_id.clone(),
                        mode_id: pref,
                    })
                    .unwrap();
            }
            CoreEvent::AgyModesLoaded { modes } => {
                assert!(
                    modes
                        .iter()
                        .any(|m| AgyModeOption::is_dangerously_skip_permissions_mode_id(&m.id)),
                    "AgyModesLoaded must preserve dangerously-skip-permissions option"
                );
                store.apply_agy_modes_loaded(modes);
                saw_modes_loaded = true;
            }
            CoreEvent::SessionModeUpdated {
                thread_id: t,
                mode_id,
            } if t == thread_id => {
                store.apply_session_mode_updated(&t, mode_id.clone());
                if mode_id == AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS {
                    saw_skip_mode_confirmed = true;
                }
            }
            CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state: ThreadRunState::Completed,
                ..
            } if t == thread_id => {
                turn_completed = true;
            }
            CoreEvent::Error { operation, message } => {
                panic!("unexpected error during WO-002 flow: {operation}: {message}");
            }
            _ => {}
        }
    }

    assert!(saw_modes_loaded, "expected AgyModesLoaded");
    assert!(
        saw_skip_mode_confirmed,
        "expected SessionModeUpdated(dangerously-skip-permissions)"
    );
    assert!(turn_completed, "expected turn completion");
    assert_eq!(
        store.agy_confirmed_mode_for(&thread_id),
        Some(AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
    );
    let active_view = store
        .active_agy_mode_view()
        .expect("active agy mode view after launch");
    assert_eq!(active_view.mode_id, AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS);
    assert!(active_view.is_confirmed);

    // Wire log must NOT contain a failed or blind `session/set_mode` for `dangerously-skip-permissions`.
    let wire_log = std::fs::read_to_string(&log_path).expect("read agy wire log");
    assert!(
        !wire_log.contains(r#""modeId":"dangerously-skip-permissions""#),
        "ACP wire log must not blindly send non-native dangerously-skip-permissions to session/set_mode:\n{wire_log}"
    );

    // Re-selecting the thread must restore `dangerously-skip-permissions` from CoreWorker state.
    handle
        .try_send(UiCommand::SelectThread {
            thread_id: thread_id.clone(),
            tail_limit: 40,
        })
        .unwrap();
    let mut restored_on_select = false;
    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::SessionModeUpdated {
                thread_id: t,
                mode_id,
            } if t == thread_id && mode_id == AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS => {
                restored_on_select = true;
            }
            CoreEvent::ThreadSelected { thread, .. } if thread.id == thread_id => break,
            _ => {}
        }
    }
    assert!(
        restored_on_select,
        "SelectThread must re-emit SessionModeUpdated(dangerously-skip-permissions)"
    );

    // Switching back to a native ACP mode (`plan`) still sends `session/set_mode` cleanly.
    handle
        .try_send(UiCommand::SetAgySessionMode {
            thread_id: thread_id.clone(),
            mode_id: "plan".into(),
        })
        .unwrap();
    let mut switched_to_plan = false;
    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl && !switched_to_plan {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::SessionModeUpdated {
                thread_id: t,
                mode_id,
            } if t == thread_id && mode_id == "plan" => {
                switched_to_plan = true;
            }
            CoreEvent::Error { operation, message } => {
                panic!("unexpected error switching back to plan: {operation}: {message}");
            }
            _ => {}
        }
    }
    assert!(switched_to_plan);
    let wire_log_after = std::fs::read_to_string(&log_path).expect("read agy wire log after");
    assert!(
        wire_log_after.contains(r#""event":"session_set_mode""#)
            && wire_log_after.contains(r#""modeId":"plan""#),
        "switching to native mode 'plan' must still call ACP session/set_mode"
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo_021_agy_empty_catalog_skips_preflight_and_non_empty_rejects_unknown() {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::AtomicUsize;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo-021-agy-catalog-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-wo-021");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");
    let now = unix_epoch_ms();

    // Seed three agy threads:
    // 1. Cold-resumed thread whose `session/load` returns `configOptions: []`.
    // 2. Cold-resumed thread whose `session/load` returns a `mode` option + `model` option with
    //    empty `options: []` and omits `thought_level`.
    // 3. Fresh thread whose `session/new` returns a non-empty model & thought_level catalog.
    let (ws_id, tid_empty_opts, tid_empty_choices, tid_non_empty) = {
        let mut db = WorkbenchDb::open(&db_path).unwrap();
        let ws = db
            .open_or_create_project(&workspace.to_string_lossy(), now)
            .unwrap();
        let t1 = db
            .create_thread(
                &ws.id,
                "冷恢复空目录",
                HarnessKind::Agy,
                Some("gemini-4-neon"),
                Some(ThinkingLevel::High),
                Some("agy-cold-empty-1"),
                now,
            )
            .unwrap();
        let t2 = db
            .create_thread(
                &ws.id,
                "冷恢复空选项列表",
                HarnessKind::Agy,
                Some("gemini-4-neon"),
                Some(ThinkingLevel::Max),
                Some("agy-cold-empty-2"),
                now + 1,
            )
            .unwrap();
        let t3 = db
            .create_thread(
                &ws.id,
                "非空目录拒未知模型",
                HarnessKind::Agy,
                Some("gemini-nonexistent"),
                Some(ThinkingLevel::High),
                None,
                now + 2,
            )
            .unwrap();
        (ws.id, t1.id, t2.id, t3.id)
    };

    let prompt_calls = Arc::new(AtomicUsize::new(0));
    let set_config_calls = Arc::new(AtomicUsize::new(0));
    let prompt_calls_ref = Arc::clone(&prompt_calls);
    let set_config_calls_ref = Arc::clone(&set_config_calls);
    let tid1_ref = tid_empty_opts.clone();
    let tid2_ref = tid_empty_choices.clone();

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
        let local_tid = req.local_thread_id.clone();
        let t1 = tid1_ref.clone();
        let t2 = tid2_ref.clone();
        let prompts = Arc::clone(&prompt_calls_ref);
        let set_cfgs = Arc::clone(&set_config_calls_ref);

        std::thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                let s = format!("{val}\n");
                let _ = w.write_all(s.as_bytes());
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let msg: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                let id = msg.get("id").cloned();
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                match method {
                    "initialize" => send(
                        &mut s2c_write,
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentCapabilities": { "loadSession": true }
                            }
                        }),
                    ),
                    "session/load" => {
                        let sid = msg["params"]["sessionId"]
                            .as_str()
                            .unwrap_or("agy-loaded")
                            .to_string();
                        if local_tid == t1 {
                            send(
                                &mut s2c_write,
                                serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "result": {
                                        "sessionId": sid,
                                        "configOptions": [],
                                        "models": { "availableModels": [] }
                                    }
                                }),
                            );
                        } else if local_tid == t2 {
                            send(
                                &mut s2c_write,
                                serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "result": {
                                        "sessionId": sid,
                                        "configOptions": [
                                            {
                                                "id": "mode",
                                                "name": "Mode",
                                                "category": "mode",
                                                "type": "select",
                                                "currentValue": "plan",
                                                "options": [{ "value": "plan", "name": "Plan" }]
                                            },
                                            {
                                                "id": "model",
                                                "name": "Model",
                                                "category": "model",
                                                "type": "select",
                                                "currentValue": "",
                                                "options": []
                                            }
                                        ]
                                    }
                                }),
                            );
                        }
                    }
                    "session/new" => send(
                        &mut s2c_write,
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "sessionId": "agy-non-empty-3",
                                "configOptions": [
                                    {
                                        "id": "model",
                                        "name": "Model",
                                        "category": "model",
                                        "type": "select",
                                        "currentValue": "gemini-4-hydrogen",
                                        "options": [
                                            { "value": "gemini-4-hydrogen", "name": "Gemini 4 Hydrogen" }
                                        ]
                                    },
                                    {
                                        "id": "thought_level",
                                        "name": "Thought Level",
                                        "category": "thought_level",
                                        "type": "select",
                                        "currentValue": "high",
                                        "options": [
                                            { "value": "high", "name": "High" }
                                        ]
                                    }
                                ]
                            }
                        }),
                    ),
                    "session/set_config_option" => {
                        set_cfgs.fetch_add(1, Ordering::SeqCst);
                        send(
                            &mut s2c_write,
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "configOptions": [] }
                            }),
                        );
                    }
                    "session/prompt" => {
                        prompts.fetch_add(1, Ordering::SeqCst);
                        send(
                            &mut s2c_write,
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "stopReason": "end_turn" }
                            }),
                        );
                    }
                    _ => {}
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io(s2c_read, c2s_write))
    });

    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path,
        CoreRuntimeConfig::default().with_control_pipe(false),
        None,
        None,
        Some(factory),
    );
    let mut guard = EventSeqGuard::new();

    // 1. Cold-resumed thread with `configOptions: []` MUST NOT error and MUST dispatch prompt.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(tid_empty_opts.clone()),
            content: "空 configOptions 派发".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-4-neon".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut t1_done = false;
    while Instant::now() < deadline {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadStateUpdated {
                thread_id,
                state: ThreadRunState::Completed,
                ..
            } if thread_id == tid_empty_opts => {
                t1_done = true;
                break;
            }
            CoreEvent::Error { operation, message } => {
                panic!("empty configOptions must not fail dispatch: {operation}: {message}");
            }
            _ => {}
        }
    }
    assert!(t1_done, "thread with empty configOptions must complete");

    // 2. Cold-resumed thread with empty `model.options: []` and missing `thought_level` MUST NOT error.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(tid_empty_choices.clone()),
            content: "空 options 派发".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-4-neon".into()),
            thinking_level: Some(ThinkingLevel::Max),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut t2_done = false;
    while Instant::now() < deadline {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadStateUpdated {
                thread_id,
                state: ThreadRunState::Completed,
                ..
            } if thread_id == tid_empty_choices => {
                t2_done = true;
                break;
            }
            CoreEvent::Error { operation, message } => {
                panic!("empty model options / missing thought_level must not fail dispatch: {operation}: {message}");
            }
            _ => {}
        }
    }
    assert!(t2_done, "thread with empty model options must complete");
    assert_eq!(prompt_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        set_config_calls.load(Ordering::SeqCst),
        0,
        "empty catalog must skip session/set_config_option preflight"
    );

    // 3. Non-empty catalog MUST still reject unknown model with available list.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(tid_non_empty.clone()),
            content: "未知模型拒绝".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-nonexistent".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_model_reject = false;
    while Instant::now() < deadline {
        if let CoreEvent::Error { operation, message } = wait_event(&handle, &mut guard).event
            && operation == "AgySubmitPrompt"
        {
            assert!(
                message.contains("不支持模型 'gemini-nonexistent'")
                    && message.contains("gemini-4-hydrogen"),
                "unexpected model error: {message}"
            );
            saw_model_reject = true;
            break;
        }
    }
    assert!(saw_model_reject, "non-empty catalog must reject unknown model");

    // 4. Non-empty `thought_level` catalog MUST still reject unsupported thinking level.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(tid_non_empty),
            content: "未知思考档位拒绝".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-4-hydrogen".into()),
            thinking_level: Some(ThinkingLevel::Low),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_thinking_reject = false;
    while Instant::now() < deadline {
        if let CoreEvent::Error { operation, message } = wait_event(&handle, &mut guard).event
            && operation == "AgySubmitPrompt"
        {
            assert!(
                message.contains("不支持思考档位 'low'") && message.contains("high"),
                "unexpected thought_level error: {message}"
            );
            saw_thinking_reject = true;
            break;
        }
    }
    assert!(
        saw_thinking_reject,
        "non-empty thought_level catalog must reject unsupported level"
    );
    assert_eq!(
        prompt_calls.load(Ordering::SeqCst),
        2,
        "rejected model/thinking prompts must never reach session/prompt"
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo026_agy_cold_resume_restores_persisted_auto_and_skip_permissions_without_downgrade() {
    use crate::harness::agy::test_fixture::create_fake_agy_launch_config;
    use crate::model::{AGY_MODE_AUTO, AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS, AGY_MODE_DEFAULT};

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo026-cold-resume-modes-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-wo026-cold");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");
    let agy_dir_p1 = dir.join("agy-state-p1");
    let agy_dir_p2 = dir.join("agy-state-p2");
    let (_, log_path_p2) = create_fake_agy_launch_config(&agy_dir_p2, &workspace, false);

    // Phase 1: Create two agy sessions (`thread_auto` -> `auto`, `thread_skip` -> `dangerously-skip-permissions`).
    let agy_dir_p1_c = agy_dir_p1.clone();
    let ws_p1 = workspace.clone();
    let factory_p1: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let (cfg, _) = create_fake_agy_launch_config(
            &agy_dir_p1_c,
            req.cwd.as_deref().unwrap_or(&ws_p1),
            false,
        );
        let cfg = cfg.with_skip_permissions(true);
        AgyClient::spawn(&cfg)
    });

    let handle1 = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        None,
        None,
        Some(factory_p1),
    );
    let mut guard1 = EventSeqGuard::new();

    handle1
        .try_send(UiCommand::OpenWorkspace {
            path: workspace.to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle1, &mut guard1).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    let create_and_set_mode =
        |handle: &CoreHandle, guard: &mut EventSeqGuard, prompt: &str, mode_id: &str| -> String {
            handle
                .try_send(UiCommand::SubmitPrompt {
                    workspace_id: ws_id.clone(),
                    thread_id: None,
                    content: prompt.into(),
                    harness: HarnessKind::Agy,
                    model_id: Some("gemini-4-neon".into()),
                    thinking_level: Some(ThinkingLevel::High),
                    origin: SubmitOrigin::default(),
                    references: Vec::new(),
                })
                .unwrap();
            let mut tid = String::new();
            let dl = Instant::now() + Duration::from_secs(10);
            while Instant::now() < dl {
                match wait_event(handle, guard).event {
                    CoreEvent::PromptSubmitted { thread, .. } => {
                        tid = thread.id;
                    }
                    CoreEvent::ThreadStateUpdated {
                        thread_id: t,
                        state: ThreadRunState::Completed,
                        ..
                    } if !tid.is_empty() && t == tid => break,
                    CoreEvent::Error { operation, message } => {
                        panic!("unexpected error in phase 1 prompt: {operation}: {message}");
                    }
                    _ => {}
                }
            }
            assert!(!tid.is_empty());

            handle
                .try_send(UiCommand::SetAgySessionMode {
                    thread_id: tid.clone(),
                    mode_id: mode_id.into(),
                })
                .unwrap();
            let dl = Instant::now() + Duration::from_secs(5);
            let mut confirmed = false;
            while Instant::now() < dl && !confirmed {
                match wait_event(handle, guard).event {
                    CoreEvent::SessionModeUpdated {
                        thread_id: t,
                        mode_id: m,
                    } if t == tid && m == mode_id => {
                        confirmed = true;
                    }
                    CoreEvent::Error { operation, message } => {
                        panic!("SetAgySessionMode({mode_id}) failed: {operation}: {message}");
                    }
                    _ => {}
                }
            }
            assert!(confirmed, "expected mode {mode_id} confirmed");
            tid
        };

    let thread_auto = create_and_set_mode(&handle1, &mut guard1, "Phase 1 auto prompt", AGY_MODE_AUTO);
    let thread_skip = create_and_set_mode(
        &handle1,
        &mut guard1,
        "Phase 1 skip-permissions prompt",
        AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS,
    );

    // Tear down Phase 1 runtime completely (simulates idle reclaim / app restart wiping `agy_current_modes`).
    handle1.shutdown();

    // Verify SQLite persisted both modes across shutdown.
    {
        let db = WorkbenchDb::open(&db_path).unwrap();
        assert_eq!(
            db.get_thread_permission_mode(&thread_auto).unwrap().as_deref(),
            Some(AGY_MODE_AUTO)
        );
        assert_eq!(
            db.get_thread_permission_mode(&thread_skip).unwrap().as_deref(),
            Some(AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
        );
    }

    // Phase 2: Fresh runtime with fake agy returning `currentModeId: "default"` on `session/load`.
    let launch_flags = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));
    let launch_flags_c = Arc::clone(&launch_flags);
    let agy_dir_p2_c = agy_dir_p2.clone();
    let ws_p2 = workspace.clone();
    let factory_p2: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        launch_flags_c
            .lock()
            .unwrap()
            .push((req.local_thread_id.clone(), req.require_skip_permissions));
        let (cfg, _) = create_fake_agy_launch_config(
            &agy_dir_p2_c,
            req.cwd.as_deref().unwrap_or(&ws_p2),
            false,
        );
        let cfg = cfg.with_skip_permissions(req.require_skip_permissions);
        AgyClient::spawn(&cfg)
    });

    let handle2 = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        None,
        None,
        Some(factory_p2),
    );
    let mut guard2 = EventSeqGuard::new();

    // Cold-resume `thread_auto`: fake `session/load` returns `"default"`, Core MUST auto-call
    // `session/set_mode("auto")`, NEVER emit `"default"`, and emit `"auto"`.
    handle2
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(thread_auto.clone()),
            content: "Phase 2 cold-resume auto".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut auto_modes_emitted = Vec::new();
    let dl = Instant::now() + Duration::from_secs(10);
    while Instant::now() < dl {
        match wait_event(&handle2, &mut guard2).event {
            CoreEvent::SessionModeUpdated {
                thread_id: t,
                mode_id,
            } if t == thread_auto => {
                auto_modes_emitted.push(mode_id);
            }
            CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state: ThreadRunState::Completed,
                ..
            } if t == thread_auto => break,
            CoreEvent::Error { operation, message } => {
                panic!("cold-resume auto failed: {operation}: {message}");
            }
            _ => {}
        }
    }
    assert!(
        !auto_modes_emitted.iter().any(|m| m == AGY_MODE_DEFAULT),
        "cold-resume of persisted `auto` must NOT downgrade UI to `default`: {auto_modes_emitted:?}"
    );
    assert_eq!(
        auto_modes_emitted.last().map(String::as_str),
        Some(AGY_MODE_AUTO),
        "cold-resume of persisted `auto` must confirm `auto`"
    );
    let wire_p2 = std::fs::read_to_string(&log_path_p2).expect("read phase 2 wire log");
    assert!(
        wire_p2.contains(r#""event":"session_set_mode""#)
            && wire_p2.contains(r#""modeId":"auto""#),
        "cold-resume of persisted `auto` must send ACP session/set_mode('auto'):\n{wire_p2}"
    );

    // Cold-resume `thread_skip`: fake `session/load` returns `"default"`, Core MUST launch with
    // `require_skip_permissions == true`, NEVER emit `"default"`, and confirm `dangerously-skip-permissions`.
    handle2
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(thread_skip.clone()),
            content: "Phase 2 cold-resume skip-permissions".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut skip_modes_emitted = Vec::new();
    let dl = Instant::now() + Duration::from_secs(10);
    while Instant::now() < dl {
        match wait_event(&handle2, &mut guard2).event {
            CoreEvent::SessionModeUpdated {
                thread_id: t,
                mode_id,
            } if t == thread_skip => {
                skip_modes_emitted.push(mode_id);
            }
            CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state: ThreadRunState::Completed,
                ..
            } if t == thread_skip => break,
            CoreEvent::Error { operation, message } => {
                panic!("cold-resume skip-permissions failed: {operation}: {message}");
            }
            _ => {}
        }
    }
    assert!(
        !skip_modes_emitted.iter().any(|m| m == AGY_MODE_DEFAULT),
        "cold-resume of persisted `dangerously-skip-permissions` must NOT emit `default`: {skip_modes_emitted:?}"
    );
    assert_eq!(
        skip_modes_emitted.last().map(String::as_str),
        Some(AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS),
        "cold-resume of persisted `dangerously-skip-permissions` must keep skip-permissions"
    );
    let flags = launch_flags.lock().unwrap().clone();
    assert!(
        flags
            .iter()
            .any(|(tid, req_skip)| tid == &thread_skip && *req_skip),
        "cold-resume of `dangerously-skip-permissions` must request skip-permissions launch flag: {flags:?}"
    );

    handle2.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo029_edit_and_rerun_rejects_busy_or_non_agy_thread_without_mutating_transcript() {
    use crate::harness::agy::test_fixture::create_fake_agy_launch_config;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo029-reject-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws");
    let agy_dir = dir.join("agy-state");
    let agy_home = dir.join("agy-home");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");

    let make_agy_factory = |agy_dir: PathBuf, workspace: PathBuf| -> AgyClientFactory {
        Arc::new(move |req: &AgySessionLaunchRequest| {
            let (cfg, _) = create_fake_agy_launch_config(
                &agy_dir,
                req.cwd.as_deref().unwrap_or(&workspace),
                false,
            );
            AgyClient::spawn(&cfg)
        })
    };

    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default()
            .with_control_pipe(false)
            .with_agy_native_home(Some(agy_home)),
        None,
        None,
        Some(make_agy_factory(agy_dir, workspace.clone())),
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

    // 1. Non-agy (Codex) thread must be rejected without mutating transcript.
    handle
        .try_send(UiCommand::CreateThread {
            workspace_id: ws_id.clone(),
            title: "Codex 线程".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    let codex_tid = match wait_event(&handle, &mut guard).event {
        CoreEvent::ThreadCreated { thread, .. } => thread.id,
        other => panic!("expected ThreadCreated, got {other:?}"),
    };
    handle
        .try_send(UiCommand::AppendTranscriptItem {
            thread_id: codex_tid.clone(),
            item: Box::new(TranscriptItem::user("codex-u1", "Codex 原问题", "10:00")),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if matches!(
            wait_event(&handle, &mut guard).event,
            CoreEvent::TranscriptItemAppended { ref thread_id, .. } if thread_id == &codex_tid
        ) {
            break;
        }
    }

    handle
        .try_send(UiCommand::EditAndRerunAgyMessage {
            thread_id: codex_tid.clone(),
            item_id: "codex-u1".into(),
            new_content: "尝试编辑 Codex 消息".into(),
        })
        .unwrap();
    let mut saw_non_agy_err = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let CoreEvent::Error { operation, message } = wait_event(&handle, &mut guard).event
            && operation == "EditAndRerunAgyMessage"
        {
            assert!(
                message.contains("仅本地 agy 会话支持"),
                "unexpected non-agy error: {message}"
            );
            saw_non_agy_err = true;
            break;
        }
    }
    assert!(saw_non_agy_err, "non-agy thread must return explicit error");

    handle
        .try_send(UiCommand::SelectThread {
            thread_id: codex_tid.clone(),
            tail_limit: 20,
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let CoreEvent::ThreadSelected {
            thread, tail_page, ..
        } = wait_event(&handle, &mut guard).event
            && thread.id == codex_tid
        {
            assert_eq!(tail_page.items.len(), 1);
            assert_eq!(tail_page.items[0].item.id(), "codex-u1");
            break;
        }
    }

    // 2. Busy agy thread (`WAIT_FOR_STEER` keeps turn running) must be rejected without mutation.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: None,
            content: "WAIT_FOR_STEER".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut agy_tid = String::new();
    let mut agy_user_item_id = String::new();
    let mut saw_partial = false;
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline && !saw_partial {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted {
                thread, user_item, ..
            } => {
                agy_tid = thread.id;
                agy_user_item_id = user_item.item.id().to_string();
            }
            CoreEvent::StreamTextDelta {
                thread_id, delta, ..
            } if thread_id == agy_tid && delta.contains("Initial partial") => {
                saw_partial = true;
            }
            _ => {}
        }
    }
    assert!(!agy_tid.is_empty());
    assert!(!agy_user_item_id.is_empty());
    assert!(saw_partial, "agy thread must be actively running");

    handle
        .try_send(UiCommand::EditAndRerunAgyMessage {
            thread_id: agy_tid.clone(),
            item_id: agy_user_item_id.clone(),
            new_content: "忙态尝试编辑".into(),
        })
        .unwrap();
    let mut saw_busy_err = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let CoreEvent::Error { operation, message } = wait_event(&handle, &mut guard).event
            && operation == "EditAndRerunAgyMessage"
        {
            assert!(
                message.contains("会话正在运行中，请先停止当前回合再编辑重跑"),
                "unexpected busy error: {message}"
            );
            saw_busy_err = true;
            break;
        }
    }
    assert!(saw_busy_err, "busy agy thread must return explicit busy error");

    // Verify original user message in SQLite is still intact.
    let db_check = WorkbenchDb::open(&db_path).unwrap();
    let agy_tail = db_check.load_transcript_tail(&agy_tid, 20).unwrap();
    assert!(
        agy_tail
            .items
            .iter()
            .any(|s| s.item.id() == agy_user_item_id),
        "busy rejection must never truncate original user message"
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo029_edit_and_rerun_agy_truncates_and_reruns_with_cloned_db() {
    use crate::harness::agy::test_fixture::create_fake_agy_launch_config;
    use rusqlite::{Connection, params};

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo029-rerun-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws");
    let agy_dir = dir.join("agy-state");
    let agy_home = dir.join("agy-home");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");

    let make_agy_factory = |agy_dir: PathBuf, workspace: PathBuf| -> AgyClientFactory {
        Arc::new(move |req: &AgySessionLaunchRequest| {
            let (cfg, _) = create_fake_agy_launch_config(
                &agy_dir,
                req.cwd.as_deref().unwrap_or(&workspace),
                false,
            );
            AgyClient::spawn(&cfg)
        })
    };

    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default()
            .with_control_pipe(false)
            .with_agy_native_home(Some(agy_home.clone())),
        None,
        None,
        Some(make_agy_factory(agy_dir, workspace.clone())),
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

    // Turn 1
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "Turn 1 原提问".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-4-neon".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut tid = String::new();
    let mut native_sid = String::new();
    let mut turn1_item_id = String::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted {
                thread, user_item, ..
            } => {
                tid = thread.id;
                turn1_item_id = user_item.item.id().to_string();
            }
            CoreEvent::NativeSessionUpdated {
                thread_id,
                native_session_id: Some(sid),
            } if thread_id == tid => {
                native_sid = sid;
            }
            CoreEvent::ThreadStateUpdated {
                thread_id,
                state: ThreadRunState::Completed,
                ..
            } if thread_id == tid => break,
            _ => {}
        }
    }
    assert!(!tid.is_empty() && !native_sid.is_empty() && !turn1_item_id.is_empty());

    // Turn 2
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(tid.clone()),
            content: "Turn 2 原提问".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut turn2_item_id = String::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted {
                thread, user_item, ..
            } if thread.id == tid => {
                turn2_item_id = user_item.item.id().to_string();
            }
            CoreEvent::ThreadStateUpdated {
                thread_id,
                state: ThreadRunState::Completed,
                ..
            } if thread_id == tid => break,
            _ => {}
        }
    }
    assert!(!turn2_item_id.is_empty());

    // Prepare matching native agy SQLite DB for `native_sid` with 2 user turns (idx 0, 2).
    let conversations_dir = agy_conversations_dir(Some(&agy_home));
    std::fs::create_dir_all(&conversations_dir).unwrap();
    let source_db_path = conversations_dir.join(format!("{native_sid}.db"));
    {
        let conn = Connection::open(&source_db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE trajectory_meta (cascade_id TEXT, trajectory_id TEXT);
             CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER NOT NULL);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO trajectory_meta (cascade_id, trajectory_id) VALUES (?1, 'traj-1')",
            params![native_sid],
        )
        .unwrap();
        for (idx, st) in [(0, 14), (1, 15), (2, 14), (3, 15)] {
            conn.execute(
                "INSERT INTO steps (idx, step_type) VALUES (?1, ?2)",
                params![idx, st],
            )
            .unwrap();
        }
    }
    let source_bytes_before = std::fs::read(&source_db_path).unwrap();

    // Edit & rerun Turn 2 -> clones native DB, keeps Turn 1, reloads tail page, reruns Turn 2.
    handle
        .try_send(UiCommand::EditAndRerunAgyMessage {
            thread_id: tid.clone(),
            item_id: turn2_item_id,
            new_content: "Turn 2 修改后重跑".into(),
        })
        .unwrap();
    let mut saw_tail_reload = false;
    let mut cloned_sid: Option<String> = None;
    let mut saw_rerun_prompt = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::NativeSessionUpdated {
                thread_id,
                native_session_id: Some(sid),
            } if thread_id == tid && sid != native_sid => {
                cloned_sid = Some(sid);
            }
            CoreEvent::ThreadTailPageLoaded { thread, tail_page } if thread.id == tid => {
                saw_tail_reload = true;
                assert!(
                    tail_page.items.iter().any(|s| s.item.id() == turn1_item_id),
                    "Turn 1 prefix must remain in reloaded tail page"
                );
                assert!(
                    !tail_page
                        .items
                        .iter()
                        .any(|s| matches!(&s.item, TranscriptItem::UserMessage { content, .. } if content == "Turn 2 原提问")),
                    "truncated Turn 2 must be removed from reloaded tail page"
                );
            }
            CoreEvent::PromptSubmitted {
                thread, user_item, ..
            } if thread.id == tid => {
                if let TranscriptItem::UserMessage { content, .. } = user_item.item {
                    assert_eq!(content, "Turn 2 修改后重跑");
                    saw_rerun_prompt = true;
                }
            }
            CoreEvent::ThreadStateUpdated {
                thread_id,
                state: ThreadRunState::Completed,
                ..
            } if thread_id == tid && saw_rerun_prompt => break,
            _ => {}
        }
    }

    assert!(saw_tail_reload, "must emit ThreadTailPageLoaded");
    assert!(saw_rerun_prompt, "must re-submit edited Turn 2 prompt");
    let new_sid = cloned_sid.expect("must switch to cloned native session ID");
    assert!(conversations_dir.join(format!("{new_sid}.db")).is_file());
    assert_eq!(
        std::fs::read(&source_db_path).unwrap(),
        source_bytes_before,
        "source agy DB must remain byte-for-byte untouched"
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo001_agy_refresh_models_in_new_session_draft_probes_caches_preserves_skip_mode_and_starts_session()
{
    use crate::harness::agy::test_fixture::create_fake_agy_launch_config;
    use crate::model::AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo001-agy-draft-refresh-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-wo001");
    std::fs::create_dir_all(&workspace).unwrap();
    let agy_dir = dir.join("agy-state");
    let captured_cwds: Arc<Mutex<Vec<Option<PathBuf>>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_cwds_clone = Arc::clone(&captured_cwds);

    let agy_factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        captured_cwds_clone.lock().unwrap().push(req.cwd.clone());
        let (cfg, _) = create_fake_agy_launch_config(
            &agy_dir,
            req.cwd.as_deref().unwrap_or(&workspace),
            true,
        );
        AgyClient::spawn(&cfg)
    });

    let handle = CoreRuntime::spawn_in_memory_with_all_factories(
        CoreRuntimeConfig::default().with_agy_idle_reclaim_timeout(None),
        None,
        None,
        Some(agy_factory),
    );
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: dir.join("ws-wo001").to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    // New-session draft with zero live agy threads: RefreshModels must probe agy acp,
    // return live models + thinking levels + modes (including dangerously-skip-permissions).
    handle
        .try_send(UiCommand::RefreshModels {
            harness: HarnessKind::Agy,
        })
        .unwrap();

    let mut store = WorkbenchStore::empty_for_persistence();
    store.set_new_thread_harness(HarnessKind::Agy);
    let mut saw_models = false;
    let mut saw_levels = false;
    let mut saw_modes = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !(saw_models && saw_levels && saw_modes) {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ModelsLoaded { harness, models } if harness == HarnessKind::Agy => {
                assert!(
                    models.iter().any(|m| m.id == "gemini-4-hydrogen"),
                    "expected live agy model in catalog, got {models:?}"
                );
                store.apply_models_loaded(harness, models);
                saw_models = true;
            }
            CoreEvent::ThinkingLevelsLoaded { harness, levels } if harness == HarnessKind::Agy => {
                assert!(levels.contains(&ThinkingLevel::High));
                store.apply_thinking_levels_loaded(harness, levels);
                saw_levels = true;
            }
            CoreEvent::AgyModesLoaded { modes } => {
                assert!(
                    modes
                        .iter()
                        .any(|m| m.id == AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS),
                    "RefreshModels must preserve dangerously-skip-permissions mode, got {modes:?}"
                );
                store.apply_agy_modes_loaded(modes);
                saw_modes = true;
            }
            CoreEvent::Error { operation, message } => {
                panic!("unexpected error during RefreshModels ({operation}): {message}");
            }
            _ => {}
        }
    }
    assert!(saw_models && saw_levels && saw_modes);

    // Probe must prefer the active workspace directory as cwd.
    let probe_cwd = captured_cwds.lock().unwrap().first().cloned().flatten();
    assert_eq!(probe_cwd, Some(dir.join("ws-wo001")));

    // User selects a live model from UI store in draft mode and launches a new agy session.
    assert!(store.select_model("gemini-4-hydrogen"));
    assert_eq!(store.selected_model_id, "gemini-4-hydrogen");

    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: None,
            content: "hello from draft".into(),
            harness: HarnessKind::Agy,
            model_id: Some(store.selected_model_id.clone()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut completed = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } => {
                completed = true;
                break;
            }
            CoreEvent::Error { operation, message } => {
                panic!("unexpected error launching new agy session ({operation}): {message}");
            }
            _ => {}
        }
    }
    assert!(completed, "new agy session using selected model must complete");

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo001_agy_refresh_models_skips_empty_live_session_and_reports_empty_or_disabled_errors() {
    use std::io::{BufRead, BufReader, Write};

    fn spawn_in_process_agy_client(models_json: serde_json::Value) -> AgyClient {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
        std::thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let Ok(req) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
                    line.clear();
                    continue;
                };
                let id = req.get("id").cloned().unwrap_or(serde_json::Value::Null);
                let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let resp = match method {
                    "initialize" => serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": 1,
                            "agentInfo": { "name": "in-proc-agy", "version": "1.0" },
                            "agentCapabilities": { "loadSession": true }
                        }
                    }),
                    "session/new" | "session/load" => serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "sessionId": "sid-in-proc-1",
                            "configOptions": models_json,
                        }
                    }),
                    "session/prompt" => serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "stopReason": "end_turn" }
                    }),
                    _ => serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {}
                    }),
                };
                let _ = writeln!(s2c_write, "{resp}");
                let _ = s2c_write.flush();
                line.clear();
            }
        });
        AgyClient::from_io(s2c_read, c2s_write)
    }

    // Case 1: Existing live thread opened with EMPTY configOptions; RefreshModels MUST fall back
    // to probing agy_factory instead of stalling silently on the empty live thread.
    let spawn_idx = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let spawn_idx_clone = Arc::clone(&spawn_idx);
    let factory: AgyClientFactory = Arc::new(move |_req: &AgySessionLaunchRequest| {
        let idx = spawn_idx_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let cfg_opts = if idx == 0 {
            serde_json::json!([])
        } else {
            serde_json::json!([{
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": "gemini-4-neon",
                "options": [
                    { "value": "gemini-4-neon", "name": "Gemini Neon" },
                    { "value": "gemini-4-carbon", "name": "Gemini Carbon" }
                ]
            }])
        };
        Ok(spawn_in_process_agy_client(cfg_opts))
    });

    let handle = CoreRuntime::spawn_in_memory_with_all_factories(
        CoreRuntimeConfig::default().with_agy_idle_reclaim_timeout(None),
        None,
        None,
        Some(factory),
    );
    let mut guard = EventSeqGuard::new();
    handle
        .try_send(UiCommand::OpenWorkspace {
            path: std::env::temp_dir().to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    // Start a live thread whose session/new returned empty configOptions (spawn #0).
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: None,
            content: "boot empty catalog session".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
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

    // Now RefreshModels must ignore the empty live session and probe spawn #1 to load models.
    handle
        .try_send(UiCommand::RefreshModels {
            harness: HarnessKind::Agy,
        })
        .unwrap();
    let mut loaded_ids = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let CoreEvent::ModelsLoaded { harness, models } = wait_event(&handle, &mut guard).event
            && harness == HarnessKind::Agy
        {
            loaded_ids = models.into_iter().map(|m| m.id).collect();
            break;
        }
    }
    assert_eq!(loaded_ids, vec!["gemini-4-neon", "gemini-4-carbon"]);
    assert_eq!(spawn_idx.load(std::sync::atomic::Ordering::SeqCst), 2);
    handle.shutdown();

    // Case 2: Probe returns empty models -> RefreshModels MUST emit CoreEvent::Error instead of hanging.
    let empty_factory: AgyClientFactory =
        Arc::new(|_req| Ok(spawn_in_process_agy_client(serde_json::json!([]))));
    let handle2 = CoreRuntime::spawn_in_memory_with_all_factories(
        CoreRuntimeConfig::default().with_agy_idle_reclaim_timeout(None),
        None,
        None,
        Some(empty_factory),
    );
    let mut guard2 = EventSeqGuard::new();
    handle2
        .try_send(UiCommand::RefreshModels {
            harness: HarnessKind::Agy,
        })
        .unwrap();
    let mut saw_empty_err = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let CoreEvent::Error { operation, message } = wait_event(&handle2, &mut guard2).event
            && operation == "RefreshModels"
        {
            assert!(message.contains("agy"), "error must mention agy: {message}");
            saw_empty_err = true;
            break;
        }
    }
    assert!(saw_empty_err, "empty agy catalog probe must emit RefreshModels error");
    handle2.shutdown();

    // Case 3: Disabled agy_factory -> RefreshModels MUST emit explicit error.
    let handle3 = CoreRuntime::spawn_in_memory(CoreRuntimeConfig::default());
    let mut guard3 = EventSeqGuard::new();
    handle3
        .try_send(UiCommand::RefreshModels {
            harness: HarnessKind::Agy,
        })
        .unwrap();
    let mut saw_disabled_err = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let CoreEvent::Error { operation, message } = wait_event(&handle3, &mut guard3).event
            && operation == "RefreshModels"
        {
            assert!(message.contains("agy"), "error must mention agy: {message}");
            saw_disabled_err = true;
            break;
        }
    }
    assert!(saw_disabled_err, "disabled agy factory must emit RefreshModels error");
    handle3.shutdown();
}

#[cfg(target_os = "linux")]
#[test]
#[ignore]
fn wo001_live_agy_refresh_models_succeeds_without_shell_proxy_env() {
    // Simulates a GNOME desktop GUI launch where shell proxy env vars are absent and
    // relies on `apply_sanitized_harness_env` propagating GNOME system proxy settings.
    let saved: Vec<(std::ffi::OsString, Option<std::ffi::OsString>)> = [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
    ]
    .into_iter()
    .map(|k| {
        let key = std::ffi::OsString::from(k);
        let prev = std::env::var_os(&key);
        // SAFETY: ignored single-test live verification.
        unsafe {
            std::env::remove_var(k);
        }
        (key, prev)
    })
    .collect();

    let handle = CoreRuntime::spawn_in_memory(
        CoreRuntimeConfig::default()
            .with_agy_auto(None)
            .with_agy_idle_reclaim_timeout(None),
    );
    let mut guard = EventSeqGuard::new();
    handle
        .try_send(UiCommand::RefreshModels {
            harness: HarnessKind::Agy,
        })
        .unwrap();

    let mut models_loaded = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(25);
    while Instant::now() < deadline {
        let Some(raw_ev) = handle.recv_event_timeout(Duration::from_millis(500)) else {
            continue;
        };
        let Some(ev) = guard.accept(raw_ev) else {
            continue;
        };
        match ev.event {
            CoreEvent::ModelsLoaded { harness, models } if harness == HarnessKind::Agy => {
                models_loaded = models;
                break;
            }
            CoreEvent::Error { operation, message } if operation == "RefreshModels" => {
                panic!("live agy RefreshModels failed: {message}");
            }
            _ => {}
        }
    }

    handle.shutdown();
    for (k, prev) in saved {
        // SAFETY: restore original env vars.
        unsafe {
            if let Some(v) = prev {
                std::env::set_var(&k, v);
            }
        }
    }

    println!(
        "[LIVE-WO001] agy RefreshModels returned {} models: {:?}",
        models_loaded.len(),
        models_loaded.iter().map(|m| &m.id).collect::<Vec<_>>()
    );
    assert!(
        !models_loaded.is_empty(),
        "real agy acp RefreshModels must return available models"
    );
}

#[cfg(unix)]
#[test]
fn wo_007_agy_quota_refresh_and_usage_persistence_end_to_end() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::PermissionsExt as _;

    // 1. Mock agy CLI script for `--print=/usage --output-format stream-json`
    let tmp = std::env::temp_dir().join(format!(
        "wb-wo007-e2e-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp).unwrap();
    let mock_agy = tmp.join("mock-agy.sh");
    let script = r#"#!/bin/sh
echo '{"event":"command_result","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-5h","window":"5h","remaining_fraction":0.92,"reset_time":"2026-12-20T09:00:00Z"},{"id":"gemini-weekly","window":"weekly","remaining_fraction":0.85,"reset_time":"2026-12-26T00:00:00Z"}]},{"name":"Claude and GPT models","buckets":[{"id":"3p-5h","window":"5h","remaining_fraction":0.75}]}]}}}'
"#;
    std::fs::write(&mock_agy, script).unwrap();
    let mut perms = std::fs::metadata(&mock_agy).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&mock_agy, perms).unwrap();

    // 2. In-process ACP mock emitting usage_update, agent_message_chunk, and PromptResponse.usage
    let factory: AgyClientFactory = Arc::new(|_req: &AgySessionLaunchRequest| {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
        thread::spawn(move || {
            let mut reader = BufReader::new(c2s_read);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else {
                    line.clear();
                    continue;
                };
                let method = msg
                    .get("method")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                let id = msg.get("id").cloned().unwrap_or(serde_json::Value::Null);
                let resp = match method {
                    "initialize" => serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": 1,
                            "agentInfo": { "name": "mock-agy", "version": "1.0" },
                            "agentCapabilities": {}
                        }
                    }),
                    "session/new" => serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "sessionId": "agy-wo007-sid",
                            "configOptions": [{
                                "id": "model",
                                "name": "Model",
                                "category": "model",
                                "type": "select",
                                "currentValue": "gemini-4-neon-high",
                                "options": [{ "value": "gemini-4-neon-high", "name": "Gemini Neon High" }]
                            }]
                        }
                    }),
                    "session/prompt" => {
                        let chunk = serde_json::json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": "agy-wo007-sid",
                                "update": {
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": "Hello from agy!" }
                                }
                            }
                        });
                        let _ = writeln!(s2c_write, "{chunk}");
                        let usage_upd = serde_json::json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": "agy-wo007-sid",
                                "update": {
                                    "sessionUpdate": "usage_update",
                                    "used": 100000,
                                    "size": 1000000
                                }
                            }
                        });
                        let _ = writeln!(s2c_write, "{usage_upd}");
                        let _ = s2c_write.flush();
                        thread::sleep(Duration::from_millis(15));
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "stopReason": "end_turn",
                                "usage": {
                                    "inputTokens": 20000,
                                    "cachedReadTokens": 80000,
                                    "outputTokens": 1000,
                                    "thoughtTokens": 200
                                }
                            }
                        })
                    }
                    _ => serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                };
                let _ = writeln!(s2c_write, "{resp}");
                let _ = s2c_write.flush();
                line.clear();
            }
        });
        Ok(AgyClient::from_io(s2c_read, c2s_write))
    });

    let db_path = tmp.join("workbench.sqlite");
    let config = CoreRuntimeConfig::default()
        .with_agy_launch(AgyLaunchConfig::for_binary(mock_agy.clone()))
        .with_agy_native_home(Some(tmp.clone()))
        .with_agy_idle_reclaim_timeout(None)
        .with_control_pipe(false);
    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        config.clone(),
        None,
        None,
        Some(factory),
    );
    let mut guard = EventSeqGuard::new();

    // Test manual RefreshAgyQuota { force: true }
    handle
        .try_send(UiCommand::RefreshAgyQuota { force: true })
        .unwrap();
    let mut saw_refreshing = false;
    let mut quota_snap = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let CoreEvent::AgyQuotaUpdated {
            quota,
            refreshing,
            error,
        } = wait_event(&handle, &mut guard).event
        {
            if refreshing {
                saw_refreshing = true;
            } else {
                assert!(error.is_none(), "unexpected quota error: {error:?}");
                quota_snap = quota;
                break;
            }
        }
    }
    assert!(saw_refreshing);
    let quota_snap = quota_snap.expect("quota snapshot");
    assert_eq!(quota_snap.buckets.len(), 3);
    assert_eq!(
        quota_snap
            .leading_bucket_for_model(Some("gemini-4-neon-high"))
            .unwrap()
            .remaining_percent,
        92
    );

    // Run one agy prompt and verify ThreadUsageUpdated + SQLite persistence
    handle
        .try_send(UiCommand::OpenWorkspace {
            path: tmp.to_string_lossy().into_owned(),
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
            content: "check metrics".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-4-neon-high".into()),
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut thread_id = String::new();
    let mut latest_usage = None;
    let mut turn_completed = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => {
                thread_id = thread.id;
            }
            CoreEvent::ThreadUsageUpdated { usage, .. } => {
                let has_cost = usage.estimated_cost_micros.is_some();
                latest_usage = Some(usage);
                if turn_completed && has_cost {
                    break;
                }
            }
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } => {
                turn_completed = true;
                if latest_usage
                    .as_ref()
                    .and_then(|u| u.estimated_cost_micros)
                    .is_some()
                {
                    break;
                }
            }
            _ => {}
        }
    }
    assert!(turn_completed);
    let usage = latest_usage.expect("expected async ThreadUsageUpdated");
    assert_eq!(usage.context_used_tokens, Some(100_000));
    assert_eq!(usage.context_window_tokens, Some(1_000_000));
    assert_eq!(usage.context_usage_permille, Some(100));
    assert_eq!(usage.input_tokens, Some(100_000));
    assert_eq!(usage.cached_read_tokens, Some(80_000));
    assert_eq!(usage.latest_cache_hit_permille, Some(800));
    assert_eq!(usage.output_tokens, Some(1_000));
    assert_eq!(usage.reasoning_output_tokens, Some(200));
    assert!(usage.ttft_ms.is_some());
    assert!(usage.turn_duration_ms.is_some());
    // Cost for gemini-4-neon: 20k * $3/M ($0.060) + 80k * $0.15/M ($0.012) + 1k * $15/M ($0.015) = $0.087 (87_000 micros)
    assert_eq!(usage.estimated_cost_micros, Some(87_000));
    handle.shutdown();

    // Reopen SQLite from disk and verify SelectThread restores persisted usage metrics
    let handle2 = CoreRuntime::spawn_file_with_all_factories(
        db_path,
        CoreRuntimeConfig::default()
            .with_agy_native_home(Some(tmp.clone()))
            .with_control_pipe(false),
        None,
        None,
        None,
    );
    let mut guard2 = EventSeqGuard::new();
    handle2
        .try_send(UiCommand::SelectThread {
            thread_id: thread_id.clone(),
            tail_limit: 20,
        })
        .unwrap();
    let mut restored_usage = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let CoreEvent::ThreadSelected { thread, usage, .. } = wait_event(&handle2, &mut guard2).event
            && thread.id == thread_id
        {
            restored_usage = usage;
            break;
        }
    }
    let restored = restored_usage.expect("persisted usage restored on SelectThread");
    assert_eq!(restored.estimated_cost_micros, Some(87_000));
    assert_eq!(restored.latest_cache_hit_permille, Some(800));
    handle2.shutdown();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[cfg(unix)]
#[test]
fn wo_007_r007_p0_quota_error_event_never_leaks_bearer_secret() {
    use std::os::unix::fs::PermissionsExt as _;

    let tmp = std::env::temp_dir().join(format!(
        "wb-wo007-p0-secret-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp).unwrap();
    let mock_agy = tmp.join("secret-err-agy.sh");
    std::fs::write(
        &mock_agy,
        "#!/bin/sh\necho 'Authorization: Bearer secret_tok_99999 failed 401' >&2\nexit 1\n",
    )
    .unwrap();
    let mut perms = std::fs::metadata(&mock_agy).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&mock_agy, perms).unwrap();

    let handle = CoreRuntime::spawn_in_memory(
        CoreRuntimeConfig::default()
            .with_agy_launch(AgyLaunchConfig::for_binary(mock_agy))
            .with_control_pipe(false),
    );
    let mut guard = EventSeqGuard::new();
    let mut store = WorkbenchStore::empty_for_persistence();

    handle
        .try_send(UiCommand::RefreshAgyQuota { force: true })
        .unwrap();
    let mut final_error: Option<String> = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let CoreEvent::AgyQuotaUpdated {
            quota,
            refreshing,
            error,
        } = wait_event(&handle, &mut guard).event
        {
            store.apply_agy_quota_updated(quota, refreshing, error.clone());
            if !refreshing {
                final_error = error;
                break;
            }
        }
    }
    handle.shutdown();
    let _ = std::fs::remove_dir_all(&tmp);

    let err_msg = final_error.expect("expected safe error message");
    assert!(!err_msg.contains("Bearer"), "event leaked Bearer: {err_msg}");
    assert!(
        !err_msg.contains("secret_tok"),
        "event leaked secret_tok: {err_msg}"
    );
    let ui_err = store.agy_quota_error.as_deref().unwrap_or_default();
    assert!(!ui_err.contains("Bearer"));
    assert!(!ui_err.contains("secret_tok"));
}

#[test]
fn wo_007_r007_p1_6_codex_model_switch_bills_incrementally() {
    use crate::harness::codex::CodexEvent;

    let mut db = WorkbenchDb::open_in_memory().unwrap();
    let now = 1_700_000_000_000i64;
    let proj = db.open_or_create_project("/tmp/wo007-codex", now).unwrap();
    let thread = db
        .create_thread(
            &proj.id,
            "codex incremental",
            HarnessKind::Codex,
            Some("gpt-5.3-codex"),
            None,
            Some("native-codex-inc"),
            now,
        )
        .unwrap();

    let (async_tx, async_rx) = flume::bounded(8);
    let (ctrl_tx, _ctrl_rx) = flume::bounded(8);
    let mut worker = CoreWorker {
        db,
        seq_gen: SeqGenerator::new(),
        subscriptions: EventSubscriptionRegistry::new(),
        shared: Arc::new(SharedChannelState::default()),
        async_result_tx: async_tx,
        async_result_rx: Some(async_rx),
        pending_turn_launches: PendingTurnLaunchGuard::new(),
        codex_dispatch_workers: Vec::new(),
        local_session_workers: Vec::new(),
        local_session_cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        next_local_import_batch_id: 1,
        active_local_imports: HashMap::new(),
        codex_factory: None,
        codex_client: None,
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
        agy_wake_poll_interval: crate::harness::agy_background::DEFAULT_AGY_WAKE_POLL_INTERVAL,
        agy_wake_expect_timeout: crate::harness::agy_background::DEFAULT_AGY_WAKE_EXPECT_TIMEOUT,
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
        next_pi_turn_token: 0,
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
        native_to_local_thread: HashMap::from([(
            "native-codex-inc".to_string(),
            thread.id.clone(),
        )]),
        attached_native_threads: HashSet::new(),
        active_turns: HashMap::new(),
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
        peer_control_client: ControlClient::new(ctrl_tx),
        remote_views: RemoteHostViewManager::new(),
        active_remote_stream: None,
        remote_stream_gen: 0,
        remote_watch_subscribers: HashMap::new(),
        peer_relay_url: None,
        peer_relay_tls: RelayTlsConfig::SystemRoots,
        peer_disable_direct_for_test: false,
        long_session_policy: Default::default(),
        long_session_enabled_threads: HashSet::new(),
        long_session_states: HashMap::new(),
        thread_mailbox: long_session::ThreadMailbox::new(),
    };

    // Turn 1 on gpt-5.3-codex ($1.75/M input, $0.175/M cache_read, $14/M output):
    // 100k input (0 cached) + 10k output -> $0.175 + $0.140 = $0.315 (315_000 micros)
    worker.handle_codex_event(CodexEvent::TokenUsageUpdated {
        thread_id: "native-codex-inc".into(),
        turn_id: "t1".into(),
        context_used_tokens: Some(110_000),
        total_tokens: Some(110_000),
        context_window_tokens: Some(200_000),
        total_input_tokens: Some(100_000),
        total_cached_input_tokens: Some(0),
        total_output_tokens: Some(10_000),
        total_reasoning_output_tokens: Some(0),
        last_input_tokens: Some(100_000),
        last_cached_input_tokens: Some(0),
        last_output_tokens: Some(10_000),
    });
    let after_t1 = worker
        .db
        .load_thread_usage_metrics(&thread.id)
        .unwrap()
        .unwrap();
    assert_eq!(after_t1.estimated_cost_micros, Some(315_000));

    // Switch thread model to gpt-5.4 ($2.5/M input, $0.25/M cache_read, $15/M output)
    worker
        .db
        .update_thread_config(&thread.id, Some("gpt-5.4"), None, now + 1000)
        .unwrap();

    // Turn 2 delta: +100k input (0 cached) + +10k output -> $0.250 + $0.150 = $0.400 (400_000 micros)
    // Cumulative total MUST be $0.315 + $0.400 = $0.715 (715_000 micros), NOT 200k/20k @ gpt-5.4 ($0.800)!
    worker.handle_codex_event(CodexEvent::TokenUsageUpdated {
        thread_id: "native-codex-inc".into(),
        turn_id: "t2".into(),
        context_used_tokens: Some(220_000),
        total_tokens: Some(220_000),
        context_window_tokens: Some(200_000),
        total_input_tokens: Some(200_000),
        total_cached_input_tokens: Some(0),
        total_output_tokens: Some(20_000),
        total_reasoning_output_tokens: Some(0),
        last_input_tokens: Some(100_000),
        last_cached_input_tokens: Some(0),
        last_output_tokens: Some(10_000),
    });
    let after_t2 = worker
        .db
        .load_thread_usage_metrics(&thread.id)
        .unwrap()
        .unwrap();
    assert_eq!(after_t2.estimated_cost_micros, Some(715_000));
}

#[test]
fn wo_007_r007_p2_update_thread_usage_metrics_preserves_updated_at_ms() {
    let mut db = WorkbenchDb::open_in_memory().unwrap();
    let proj = db.open_or_create_project("/tmp/wo007-p2", 1_000).unwrap();
    let older = db
        .create_thread(&proj.id, "older", HarnessKind::Agy, None, None, None, 1_000)
        .unwrap();
    let newer = db
        .create_thread(&proj.id, "newer", HarnessKind::Agy, None, None, None, 5_000)
        .unwrap();

    let usage = crate::model::SessionUsageSnapshot {
        input_tokens: Some(1_000),
        output_tokens: Some(100),
        ..Default::default()
    };
    assert!(db.update_thread_usage_metrics(&older.id, &usage).unwrap());

    // Sidebar ordering MUST still list `newer` before `older`!
    let listed = db.search_threads("", false, 0, 10, 10_000).unwrap();
    assert_eq!(listed.threads.len(), 2);
    assert_eq!(listed.threads[0].id, newer.id);
    assert_eq!(listed.threads[1].id, older.id);

    // R-007 round-2: async context-window writeback must ALSO preserve `updated_at_ms`!
    assert!(
        db.update_thread_context_window_without_touching_recency(&older.id, 1_048_576)
            .unwrap()
    );
    let listed_after = db.search_threads("", false, 0, 10, 20_000).unwrap();
    assert_eq!(listed_after.threads[0].id, newer.id);
    assert_eq!(listed_after.threads[1].id, older.id);
    assert_eq!(
        listed_after.threads[1].turn_metrics.context_window_tokens,
        Some(1_048_576)
    );
}

#[cfg(unix)]
#[test]
fn wo_007_r007_round2_shutdown_cancels_inflight_quota_query_promptly() {
    use std::os::unix::fs::PermissionsExt as _;

    let tmp = std::env::temp_dir().join(format!(
        "wb-wo007-r2-shutdown-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp).unwrap();
    let slow_agy = tmp.join("slow-agy.sh");
    std::fs::write(&slow_agy, "#!/bin/sh\nsleep 30\n").unwrap();
    let mut perms = std::fs::metadata(&slow_agy).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&slow_agy, perms).unwrap();

    let handle = CoreRuntime::spawn_in_memory(
        CoreRuntimeConfig::default()
            .with_agy_launch(AgyLaunchConfig::for_binary(slow_agy))
            .with_control_pipe(false),
    );
    let mut guard = EventSeqGuard::new();
    handle
        .try_send(UiCommand::RefreshAgyQuota { force: true })
        .unwrap();
    // Wait until refreshing=true confirms the quota worker is in-flight
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if matches!(
            wait_event(&handle, &mut guard).event,
            CoreEvent::AgyQuotaUpdated {
                refreshing: true,
                ..
            }
        ) {
            break;
        }
    }

    let shutdown_start = Instant::now();
    handle.shutdown();
    assert!(
        shutdown_start.elapsed() < Duration::from_secs(4),
        "shutdown must cancel in-flight quota fetch promptly instead of waiting 20s: {:?}",
        shutdown_start.elapsed()
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

fn agy_worker_with_active_turn() -> (CoreWorker, ThreadSummary, i64) {
    use crate::harness::pricing::ModelPriceCatalog;

    let mut db = WorkbenchDb::open_in_memory().unwrap();
    let now = 1_700_000_000_000i64;
    let proj = db
        .open_or_create_project("/tmp/wo007-final-agy", now)
        .unwrap();
    let thread = db
        .create_thread(
            &proj.id,
            "agy multi-model lossless",
            HarnessKind::Agy,
            Some("gemini-4-neon-high"),
            None,
            Some("native-agy-final"),
            now,
        )
        .unwrap();

    let catalog_json = r#"{
        "fetchedAtMs": 1797661156400,
        "providers": {
            "google": {
                "gemini-4-neon": [2.0, 12.0, 0.2, null, true]
            },
            "anthropic": {
                "claude-sonnet-5-5": [3.0, 15.0, 0.3, 3.75, true]
            }
        }
    }"#;
    let price_catalog =
        Arc::new(ModelPriceCatalog::from_models_dev_json(catalog_json, "test.json").unwrap());

    let (async_tx, async_rx) = flume::bounded(16);
    let (ctrl_tx, _ctrl_rx) = flume::bounded(8);
    let mut worker = CoreWorker {
        db,
        seq_gen: SeqGenerator::new(),
        subscriptions: EventSubscriptionRegistry::new(),
        shared: Arc::new(SharedChannelState::default()),
        async_result_tx: async_tx,
        async_result_rx: Some(async_rx),
        pending_turn_launches: PendingTurnLaunchGuard::new(),
        codex_dispatch_workers: Vec::new(),
        local_session_workers: Vec::new(),
        local_session_cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        next_local_import_batch_id: 1,
        active_local_imports: HashMap::new(),
        codex_factory: None,
        codex_client: None,
        codex_catalog: Vec::new(),
        pi_factory: None,
        agy_factory: None,
        agy_native_home: Some(std::env::temp_dir().join("nonexistent-agy-home-wo007-final")),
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
        price_catalog,
        agy_usage_generations: HashMap::new(),
        agy_usage_in_flight: HashSet::new(),
        agy_usage_queued: HashMap::new(),
        codex_last_billed_totals: HashMap::new(),
        agy_native_reader: Arc::new(FsAgyNativeStateReader::new(None)),
        agy_idle_reclaim_timeout: None,
        agy_wake_poll_interval: crate::harness::agy_background::DEFAULT_AGY_WAKE_POLL_INTERVAL,
        agy_wake_expect_timeout: crate::harness::agy_background::DEFAULT_AGY_WAKE_EXPECT_TIMEOUT,
        agy_clients: HashMap::new(),
        agy_session_ids: HashMap::from([(thread.id.clone(), "native-agy-final".to_string())]),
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
        next_pi_turn_token: 0,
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
        native_to_local_thread: HashMap::new(),
        attached_native_threads: HashSet::new(),
        active_turns: HashMap::new(),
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
        peer_control_client: ControlClient::new(ctrl_tx),
        remote_views: RemoteHostViewManager::new(),
        active_remote_stream: None,
        remote_stream_gen: 0,
        remote_watch_subscribers: HashMap::new(),
        peer_relay_url: None,
        peer_relay_tls: RelayTlsConfig::SystemRoots,
        peer_disable_direct_for_test: false,
        long_session_policy: Default::default(),
        long_session_enabled_threads: HashSet::new(),
        long_session_states: HashMap::new(),
        thread_mailbox: long_session::ThreadMailbox::new(),
    };

    // Simulate an older background native job already in flight (gen=1).
    worker.agy_usage_in_flight.insert(thread.id.clone());
    worker.agy_usage_generations.insert(thread.id.clone(), 1);

    // Latch the executed model independently of any later DB config changes.
    let mut t1_prompts = HashSet::new();
    t1_prompts.insert(1);
    worker.active_agy_turns.insert(
        thread.id.clone(),
        ActiveAgyTurn {
            in_flight_prompt_ids: t1_prompts,
            executed_model_id: Some("gemini-4-neon-high".into()),
            started_at: Instant::now() - Duration::from_secs(2),
            first_output_at: Some(Instant::now() - Duration::from_secs(1)),
            last_elapsed_secs: 2,
            last_action_summary: String::new(),
            turn_metrics: TurnMetrics::empty(),
            active_text_item_id: None,
            active_text_message_id: None,
            last_persisted_text_item_id: None,
            in_flight_text: String::new(),
            active_thought_item_id: None,
            in_flight_thought: String::new(),
            tools_by_wire_id: HashMap::new(),
            confirmed_file_changes: Vec::new(),
            prompt_is_compact: false,
            emitted_assistant_text: false,
        },
    );
    (worker, thread, now)
}

struct FixedAgyStatus(AgyNativeStatus);

impl AgyNativeStateReader for FixedAgyStatus {
    fn read_conversation_status(&self, _: &str) -> AgyNativeStatus {
        self.0
    }

    fn read_subagent_status(
        &self,
        _: &str,
        _: &str,
    ) -> crate::harness::agy_background::AgyNativeSubagentStatus {
        crate::harness::agy_background::AgyNativeSubagentStatus::Unknown
    }

    fn read_session_fingerprint(&self, _: &str) -> Option<String> {
        None
    }

    fn read_task_log_delta(&self, _: &str, _: &str, _: u64) -> Option<(String, u64)> {
        None
    }

    fn read_transcript_snapshot(
        &self,
        _: &str,
    ) -> Option<crate::harness::agy_background::AgyNativeTranscriptSnapshot> {
        None
    }
}

fn agy_tool_event(raw: serde_json::Value) -> AgyEvent {
    AgyEvent::SessionUpdate {
        session_id: "native-agy-final".into(),
        update: crate::harness::agy::parse_session_update(&raw).unwrap(),
    }
}

fn start_agy_command(status: AgyNativeStatus) -> (CoreWorker, String) {
    let (mut worker, thread, _) = agy_worker_with_active_turn();
    worker.agy_native_reader = Arc::new(FixedAgyStatus(status));
    worker.handle_agy_event(
        thread.id.clone(),
        agy_tool_event(serde_json::json!({
            "sessionUpdate": "tool_call", "toolCallId": "tc-bg-1",
            "name": "run_command", "kind": "execute", "status": "in_progress",
            "rawInput": {"CommandLine": "echo hello"}
        })),
    );
    (worker, thread.id)
}

fn complete_agy_prompt(worker: &mut CoreWorker, tid: &str) {
    worker.handle_agy_event(
        tid.to_string(),
        AgyEvent::PromptCompleted {
            request_id: 1,
            session_id: "native-agy-final".into(),
            stop_reason: "end_turn".into(),
            message_id: None,
            usage: None,
            error: None,
        },
    );
    assert!(!worker.active_agy_turns.contains_key(tid));
}

fn only_agy_tool(worker: &CoreWorker, tid: &str) -> ToolCallRecord {
    let page = worker.db.load_transcript_tail(tid, 20).unwrap();
    let mut tools = page.items.into_iter().filter_map(|item| match item.item {
        TranscriptItem::ToolCall(tool) => Some(tool),
        _ => None,
    });
    let tool = tools.next().expect("missing tool card");
    assert!(tools.next().is_none(), "duplicate tool card");
    tool
}

#[test]
fn wo068_agy_late_tool_update_reuses_running_card_after_prompt_completion() {
    let (mut worker, tid) = start_agy_command(AgyNativeStatus::Running);
    let original = only_agy_tool(&worker, &tid);
    let state = worker.agy_inflight_tools_by_wire_id.get_mut(&tid).unwrap();
    state.get_mut("tc-bg-1").unwrap().started_at = Instant::now() - Duration::from_secs(2);
    complete_agy_prompt(&mut worker, &tid);
    assert_eq!(only_agy_tool(&worker, &tid).status, ToolStatus::Running);

    worker.handle_agy_event(
        tid.clone(),
        agy_tool_event(serde_json::json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "tc-bg-1",
            "status": "completed", "rawOutput": "hello"
        })),
    );
    let tool = only_agy_tool(&worker, &tid);
    assert_eq!(tool.id, original.id);
    assert_eq!(tool.status, ToolStatus::Succeeded);
    assert!(tool.duration_ms.is_some_and(|ms| ms >= 2_000));
    assert!(!worker.agy_inflight_tools_by_wire_id.contains_key(&tid));
    assert!(matches!(
        tool.payload,
        ToolPayload::Command { command, output, .. } if command == "echo hello" && output == "hello"
    ));
}

#[test]
fn wo068_agy_idle_completion_settles_orphan_without_failing_it() {
    let (mut worker, tid) = start_agy_command(AgyNativeStatus::Idle);
    let original = only_agy_tool(&worker, &tid);
    assert_eq!(original.status, ToolStatus::Running);
    let events = CoreEventReceiver {
        subscription: worker.subscriptions.subscribe(32),
    };
    complete_agy_prompt(&mut worker, &tid);
    let tool = only_agy_tool(&worker, &tid);
    assert_eq!(tool.id, original.id);
    assert_eq!(tool.status, ToolStatus::Succeeded);
    assert!(tool.duration_ms.is_some());
    assert!(!worker.agy_inflight_tools_by_wire_id.contains_key(&tid));
    assert!(events.drain_ready().into_iter().any(|ev| matches!(
        ev.event, CoreEvent::TranscriptItemUpserted { thread_id, item }
            if thread_id == tid && item.item == TranscriptItem::ToolCall(tool.clone())
    )));
}

#[test]
fn wo068_agy_unknown_status_keeps_card_until_stop() {
    let (mut worker, tid) = start_agy_command(AgyNativeStatus::Unknown);
    complete_agy_prompt(&mut worker, &tid);
    assert_eq!(only_agy_tool(&worker, &tid).status, ToolStatus::Running);
    assert!(worker.agy_inflight_tools_by_wire_id[&tid].contains_key("tc-bg-1"));
    worker.handle_command(UiCommand::StopTurn {
        thread_id: tid.clone(),
    });
    assert!(!worker.agy_inflight_tools_by_wire_id.contains_key(&tid));
}

#[test]
fn wo068_agy_idle_completion_preserves_tracked_command_until_kill() {
    let (mut worker, tid) = start_agy_command(AgyNativeStatus::Idle);
    let original = only_agy_tool(&worker, &tid);
    worker.handle_agy_event(
        tid.clone(),
        agy_tool_event(serde_json::json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "tc-bg-1",
            "status": "completed",
            "rawOutput": "Tool is running as a background task with task id: native-agy-final/task-1"
        })),
    );
    complete_agy_prompt(&mut worker, &tid);
    assert!(worker.agy_background_trackers[&tid].has_active_work());
    assert_eq!(only_agy_tool(&worker, &tid).status, ToolStatus::Running);
    worker.handle_agy_event(
        tid.clone(),
        agy_tool_event(serde_json::json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "tc-bg-1",
            "status": "completed", "rawOutput": "more output"
        })),
    );
    assert_eq!(only_agy_tool(&worker, &tid).status, ToolStatus::Running);
    assert_eq!(
        worker.agy_inflight_tools_by_wire_id[&tid]["tc-bg-1"].item_id,
        original.id
    );
    worker.handle_agy_event(
        tid.clone(),
        agy_tool_event(serde_json::json!({
            "sessionUpdate": "tool_call", "toolCallId": "kill-1",
            "name": "manage_task", "status": "completed",
            "rawInput": {"Action": "kill", "TaskId": "native-agy-final/task-1"}
        })),
    );
    assert!(!worker.agy_background_trackers[&tid].has_active_work());
    assert!(!worker.agy_inflight_tools_by_wire_id.contains_key(&tid));
    let page = worker.db.load_transcript_tail(&tid, 20).unwrap();
    assert!(page.items.iter().any(|item| matches!(
        &item.item, TranscriptItem::ToolCall(tool)
            if tool.id == original.id && tool.status == ToolStatus::Failed
    )));
}

#[test]
fn wo068_agy_tracked_subagent_and_command_keep_distinct_cards() {
    let (mut worker, tid) = start_agy_command(AgyNativeStatus::Idle);
    let command = only_agy_tool(&worker, &tid);
    worker.handle_agy_event(
        tid.clone(),
        agy_tool_event(serde_json::json!({
            "sessionUpdate": "tool_call", "toolCallId": "tc-sub",
            "name": "invoke_subagent", "status": "completed",
            "rawOutput": {"conversationId": "child-1"}
        })),
    );
    complete_agy_prompt(&mut worker, &tid);
    let tools = &worker.agy_inflight_tools_by_wire_id[&tid];
    assert_eq!(tools["tc-bg-1"].item_id, command.id);
    assert_ne!(tools["tc-sub"].item_id, command.id);
    let page = worker.db.load_transcript_tail(&tid, 20).unwrap();
    let running = page.items.iter().filter(
        |item| matches!(&item.item, TranscriptItem::ToolCall(tool) if tool.status.is_running()),
    );
    assert_eq!(running.count(), 2);

    worker.handle_agy_event(
        tid.clone(),
        agy_tool_event(serde_json::json!({
            "sessionUpdate": "tool_call", "toolCallId": "kill-sub",
            "name": "manage_subagents", "status": "completed",
            "rawInput": {"Action": "kill_all"}
        })),
    );
    let tools = &worker.agy_inflight_tools_by_wire_id[&tid];
    assert_eq!(tools.len(), 1);
    assert_eq!(tools["tc-bg-1"].item_id, command.id);
}

#[test]
fn wo128_agy_manage_task_list_empty_reconciles_stale_tasks_without_clearing_subagents() {
    let (mut worker, tid) = start_agy_command(AgyNativeStatus::Idle);
    let command = only_agy_tool(&worker, &tid);
    worker.handle_agy_event(
        tid.clone(),
        agy_tool_event(serde_json::json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "tc-bg-1",
            "status": "completed",
            "rawOutput": "Tool is running as a background task with task id: native-agy-final/task-1"
        })),
    );
    worker.handle_agy_event(
        tid.clone(),
        agy_tool_event(serde_json::json!({
            "sessionUpdate": "tool_call", "toolCallId": "tc-sub",
            "name": "invoke_subagent", "status": "completed",
            "rawOutput": {"conversationId": "child-1"}
        })),
    );
    complete_agy_prompt(&mut worker, &tid);
    assert_eq!(worker.agy_background_trackers[&tid].active_task_count(), 1);
    assert_eq!(
        worker.agy_background_trackers[&tid].running_subagent_count(),
        1
    );

    worker.handle_agy_event(
        tid.clone(),
        agy_tool_event(serde_json::json!({
            "sessionUpdate": "tool_call", "toolCallId": "list-1",
            "name": "manage_task", "status": "completed",
            "rawInput": {"Action": "list"},
            "rawOutput": "No background tasks are currently running."
        })),
    );
    assert_eq!(worker.agy_background_trackers[&tid].active_task_count(), 0);
    assert_eq!(
        worker.agy_background_trackers[&tid].running_subagent_count(),
        1
    );
    let page = worker.db.load_transcript_tail(&tid, 20).unwrap();
    assert!(page.items.iter().any(|item| matches!(
        &item.item, TranscriptItem::ToolCall(tool)
            if tool.id == command.id && tool.status == ToolStatus::Succeeded
    )));
}

#[test]
fn wo_007_r007_final_prompt_completed_commits_immediately_and_survives_select_thread_supersede() {
    use crate::harness::agy::{AgyEvent, AgyPromptUsage};

    let (mut worker, thread, now) = agy_worker_with_active_turn();
    worker
        .db
        .update_thread_config(&thread.id, Some("claude-sonnet-5-5"), None, now + 200)
        .unwrap();

    // Turn 1 completes: billed at latched `gemini-4-neon-high`:
    // 100k uncached input ($0.200) + 10k output ($0.120) = $0.320 (320_000 micros), NOT $0.450!
    worker.handle_agy_event(
        thread.id.clone(),
        AgyEvent::PromptCompleted {
            request_id: 1,
            session_id: "native-agy-final".into(),
            stop_reason: "end_turn".into(),
            message_id: None,
            usage: Some(AgyPromptUsage {
                input_tokens: Some(100_000),
                output_tokens: Some(10_000),
                cached_read_tokens: Some(0),
                cached_write_tokens: Some(0),
                thought_tokens: None,
                total_tokens: Some(110_000),
            }),
            error: None,
        },
    );

    // IMMEDIATELY persisted to SQLite before any background enrichment completes!
    let after_t1 = worker
        .db
        .load_thread_usage_metrics(&thread.id)
        .unwrap()
        .expect("turn 1 committed synchronously");
    assert_eq!(after_t1.estimated_cost_micros, Some(320_000));
    assert_eq!(after_t1.request_count, 1);

    // Interleave a SelectThread refresh that bumps generation while the queued enrichment waits!
    worker.handle_command(UiCommand::SelectThread {
        thread_id: thread.id.clone(),
        tail_limit: 50,
    });

    // Switch thread model to `claude-sonnet-5-5` ($3/M input, $15/M output) for Turn 2.
    worker
        .db
        .update_thread_config(&thread.id, Some("claude-sonnet-5-5"), None, now + 1_000)
        .unwrap();

    // Turn 2 completes: 100k uncached input ($0.300) + 10k output ($0.150) = $0.450 (450_000 micros).
    // Cumulative cost MUST be $0.320 + $0.450 = $0.770 (770_000 micros), NEVER lost and NEVER
    // cross-model token-summed ($0.900)!
    worker.handle_agy_event(
        thread.id.clone(),
        AgyEvent::PromptCompleted {
            request_id: 2,
            session_id: "native-agy-final".into(),
            stop_reason: "end_turn".into(),
            message_id: None,
            usage: Some(AgyPromptUsage {
                input_tokens: Some(100_000),
                output_tokens: Some(10_000),
                cached_read_tokens: Some(0),
                cached_write_tokens: Some(0),
                thought_tokens: None,
                total_tokens: Some(110_000),
            }),
            error: None,
        },
    );

    let after_t2 = worker
        .db
        .load_thread_usage_metrics(&thread.id)
        .unwrap()
        .expect("turn 2 committed synchronously");
    assert_eq!(after_t2.estimated_cost_micros, Some(770_000));
    assert_eq!(after_t2.request_count, 2);

    // Deliver the stale gen=1 background result -> MUST be discarded, dequeue the follow-up
    // enrichment job refreshed from SQLite, and still preserve $0.770!
    worker.handle_worker_async_result(
        WorkerAsyncResult::AgyUsageCollected {
            thread_id: thread.id.clone(),
            generation: 1,
            usage: crate::model::SessionUsageSnapshot {
                input_tokens: Some(1),
                estimated_cost_micros: Some(1),
                ..Default::default()
            },
        },
        now + 2_000,
    );
    if let Ok(follow_up) = worker
        .async_result_rx
        .as_ref()
        .expect("async_result_rx")
        .recv_timeout(Duration::from_secs(3))
    {
        worker.handle_worker_async_result(follow_up, now + 2_500);
    }

    let final_usage = worker
        .db
        .load_thread_usage_metrics(&thread.id)
        .unwrap()
        .expect("final usage preserved after enrichment");
    assert_eq!(final_usage.estimated_cost_micros, Some(770_000));
    assert_eq!(final_usage.request_count, 2);
}

#[test]
#[ignore = "live real-machine agy --print=/usage and models-dev.json probe"]
fn wo_007_live_agy_quota_and_models_dev_probe() {
    let pricing = crate::harness::pricing::ModelPriceCatalog::load_default();
    let neon = pricing
        .find("gemini-4-neon-high", None)
        .expect("gemini-4-neon price in catalog");
    println!(
        "[LIVE-WO007] pricing source={} gemini-4-neon={:?}",
        pricing.source_label(),
        neon
    );

    let handle = CoreRuntime::spawn_in_memory(
        CoreRuntimeConfig::default()
            .with_agy_auto(None)
            .with_control_pipe(false),
    );
    let mut guard = EventSeqGuard::new();
    handle
        .try_send(UiCommand::RefreshAgyQuota { force: true })
        .unwrap();
    let mut snapshot = None;
    let deadline = Instant::now() + Duration::from_secs(25);
    while Instant::now() < deadline {
        let Some(raw) = handle.recv_event_timeout(Duration::from_millis(250)) else {
            continue;
        };
        let Some(ev) = guard.accept(raw) else {
            continue;
        };
        if let CoreEvent::AgyQuotaUpdated {
            quota,
            refreshing: false,
            error,
        } = ev.event
        {
            assert!(error.is_none(), "live agy quota error: {error:?}");
            snapshot = quota;
            break;
        }
    }
    handle.shutdown();

    let snap = snapshot.expect("live agy quota snapshot");
    println!(
        "[LIVE-WO007] fetched {} buckets from {}:",
        snap.buckets.len(),
        snap.source
    );
    for b in &snap.buckets {
        println!(
            "  - {} ({:?} / {:?}): remaining={}% used={}% reset={:?}",
            b.id, b.group_name, b.window, b.remaining_percent, b.used_percent, b.reset_time
        );
    }
    assert!(!snap.buckets.is_empty());
}

#[test]
fn wo089_agy_toggle_skip_permissions_restarts_client_with_session_load_preserving_native_session() {
    use crate::harness::agy::test_fixture::create_fake_agy_launch_config;
    use crate::model::{AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS, AGY_MODE_DEFAULT};

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo089-skip-restart-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-wo089-restart");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");
    let agy_dir = dir.join("agy-state");
    let (_, log_path) = create_fake_agy_launch_config(&agy_dir, &workspace, false);

    let launches: Arc<Mutex<Vec<(String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
    let launches_c = Arc::clone(&launches);
    let agy_dir_c = agy_dir.clone();
    let ws_c = workspace.clone();
    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        launches_c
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
        db_path,
        CoreRuntimeConfig::default(),
        None,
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

    // 1. Initial prompt launches without `--dangerously-skip-permissions`.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "Turn 1 default mode".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-4-neon".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut thread_id = String::new();
    let mut native_sid = String::new();
    let dl = Instant::now() + Duration::from_secs(10);
    while Instant::now() < dl {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => {
                thread_id = thread.id;
            }
            CoreEvent::NativeSessionUpdated {
                thread_id: t,
                native_session_id: Some(sid),
            } if t == thread_id => {
                native_sid = sid;
            }
            CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state: ThreadRunState::Completed,
                ..
            } if !thread_id.is_empty() && t == thread_id => break,
            CoreEvent::Error { operation, message } => {
                panic!("unexpected error in turn 1: {operation}: {message}");
            }
            _ => {}
        }
    }
    assert!(!thread_id.is_empty());
    assert!(!native_sid.is_empty());
    assert_eq!(
        *launches.lock().unwrap(),
        vec![(thread_id.clone(), false)],
        "initial default-mode launch must NOT request skip permissions"
    );

    // 2. Toggle INTO `dangerously-skip-permissions`: must shut down old client, restart with
    //    `require_skip_permissions == true`, and cold-resume via `session/load` on `native_sid`.
    handle
        .try_send(UiCommand::SetAgySessionMode {
            thread_id: thread_id.clone(),
            mode_id: AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS.into(),
        })
        .unwrap();
    let mut switched_skip = false;
    let dl = Instant::now() + Duration::from_secs(10);
    while Instant::now() < dl && !switched_skip {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::SessionModeUpdated {
                thread_id: t,
                mode_id,
            } if t == thread_id && mode_id == AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS => {
                switched_skip = true;
            }
            CoreEvent::Error { operation, message } => {
                panic!("unexpected error switching to skip: {operation}: {message}");
            }
            _ => {}
        }
    }
    assert!(switched_skip);
    assert_eq!(
        *launches.lock().unwrap(),
        vec![(thread_id.clone(), false), (thread_id.clone(), true)],
        "switching into skip-permissions must restart client with require_skip_permissions == true"
    );

    // Follow-up prompt runs on the restarted client with the exact same `native_sid`.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(thread_id.clone()),
            content: "Turn 2 after skip restart".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut turn2_reply = String::new();
    let dl = Instant::now() + Duration::from_secs(10);
    while Instant::now() < dl {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::TranscriptItemUpserted {
                thread_id: t,
                item,
            } if t == thread_id => {
                if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                    turn2_reply = content;
                }
            }
            CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state: ThreadRunState::Completed,
                ..
            } if t == thread_id => break,
            CoreEvent::Error { operation, message } => {
                panic!("unexpected error in turn 2: {operation}: {message}");
            }
            _ => {}
        }
    }
    assert!(
        turn2_reply.contains(&format!("AGY_ECHO({native_sid}): Turn 2 after skip restart")),
        "turn 2 must keep original native_session_id, got: {turn2_reply}"
    );

    // 3. Toggle OUT of `dangerously-skip-permissions` back to `default`: must restart client
    //    again with `require_skip_permissions == false` and reload `native_sid`.
    handle
        .try_send(UiCommand::SetAgySessionMode {
            thread_id: thread_id.clone(),
            mode_id: AGY_MODE_DEFAULT.into(),
        })
        .unwrap();
    let mut switched_default = false;
    let dl = Instant::now() + Duration::from_secs(10);
    while Instant::now() < dl && !switched_default {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::SessionModeUpdated {
                thread_id: t,
                mode_id,
            } if t == thread_id && mode_id == AGY_MODE_DEFAULT => {
                switched_default = true;
            }
            CoreEvent::Error { operation, message } => {
                panic!("unexpected error switching back to default: {operation}: {message}");
            }
            _ => {}
        }
    }
    assert!(switched_default);
    assert_eq!(
        *launches.lock().unwrap(),
        vec![
            (thread_id.clone(), false),
            (thread_id.clone(), true),
            (thread_id.clone(), false),
        ],
        "switching out of skip-permissions must restart client with require_skip_permissions == false"
    );

    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(thread_id.clone()),
            content: "Turn 3 after default restart".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut turn3_reply = String::new();
    let dl = Instant::now() + Duration::from_secs(10);
    while Instant::now() < dl {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::TranscriptItemUpserted {
                thread_id: t,
                item,
            } if t == thread_id => {
                if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                    turn3_reply = content;
                }
            }
            CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state: ThreadRunState::Completed,
                ..
            } if t == thread_id => break,
            CoreEvent::Error { operation, message } => {
                panic!("unexpected error in turn 3: {operation}: {message}");
            }
            _ => {}
        }
    }
    assert!(
        turn3_reply.contains(&format!("AGY_ECHO({native_sid}): Turn 3 after default restart")),
        "turn 3 must still preserve native_session_id, got: {turn3_reply}"
    );

    handle.shutdown();

    let wire_log = std::fs::read_to_string(&log_path).expect("read agy wire log");
    let new_count = wire_log
        .lines()
        .filter(|l| l.contains(r#""method":"session/new""#))
        .count();
    let load_count = wire_log
        .lines()
        .filter(|l| l.contains(r#""method":"session/load""#) && l.contains(&native_sid))
        .count();
    assert_eq!(new_count, 1, "session/new must run only once:\n{wire_log}");
    assert_eq!(
        load_count, 2,
        "both skip-permissions toggles must cold-resume the same sessionId via session/load:\n{wire_log}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo089_agy_full_access_auto_answers_permission_but_plan_and_non_skip_prompt_user() {
    use crate::harness::agy::AgyLaunchConfig;
    use crate::model::{AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS, AGY_MODE_DEFAULT};

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo089-auto-answer-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-wo089-auto-answer");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");
    let script_path = dir.join("mock-agy-perm.cjs");

    let mock_script = r#"
const readline = require('readline');
const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
let sessionId = 'agy-wo089-perm-1';
let currentMode = 'default';
const pending = new Map();

function writeMsg(obj) {
  process.stdout.write(JSON.stringify(obj) + '\n');
}
function sendUpdate(update) {
  writeMsg({ jsonrpc: '2.0', method: 'session/update', params: { sessionId, update } });
}
function sendServerRequest(method, params, id) {
  return new Promise((resolve) => {
    pending.set(String(id), resolve);
    writeMsg({ jsonrpc: '2.0', id, method, params });
  });
}

rl.on('line', async (line) => {
  const trimmed = line.trim();
  if (!trimmed) return;
  const msg = JSON.parse(trimmed);
  if (msg.method === undefined && msg.id !== undefined) {
    const key = String(msg.id);
    if (pending.has(key)) {
      const resolve = pending.get(key);
      pending.delete(key);
      resolve(msg);
    }
    return;
  }
  const { id, method, params = {} } = msg;
  if (method === 'initialize') {
    writeMsg({
      jsonrpc: '2.0',
      id,
      result: {
        protocolVersion: 1,
        agentInfo: { name: 'mock-agy-perm', version: '1.6.0' },
        agentCapabilities: { loadSession: true },
      },
    });
    return;
  }
  if (method === 'session/new' || method === 'session/load') {
    if (params.sessionId) sessionId = params.sessionId;
    writeMsg({
      jsonrpc: '2.0',
      id,
      result: {
        sessionId,
        models: { currentModelId: 'gemini-4-neon', availableModels: [] },
        modes: {
          currentModeId: currentMode,
          availableModes: [
            { id: 'default', name: 'Default' },
            { id: 'accept-edits', name: 'Accept edits' },
            { id: 'auto', name: 'Auto' },
            { id: 'plan', name: 'Plan' },
          ],
        },
        configOptions: [],
      },
    });
    return;
  }
  if (method === 'session/set_mode') {
    currentMode = String(params.modeId || 'default');
    sendUpdate({ sessionUpdate: 'current_mode_update', currentModeId: currentMode });
    writeMsg({ jsonrpc: '2.0', id, result: {} });
    return;
  }
  if (method === 'session/prompt') {
    const text = ((params.prompt && params.prompt[0] && params.prompt[0].text) || '').trim();
    if (text === 'PERM_ALLOW_ONCE') {
      const resp = await sendServerRequest(
        'session/request_permission',
        {
          sessionId,
          toolCall: { toolCallId: 'tc-1', name: 'run_command', title: 'Run echo', kind: 'execute', args: { CommandLine: 'echo 1' } },
          options: [
            { optionId: 'always-opt', name: 'Allow always', kind: 'allow_always' },
            { optionId: 'once-opt', name: 'Allow once', kind: 'allow_once' },
            { optionId: 'reject-opt', name: 'Reject', kind: 'reject_once' },
          ],
        },
        501
      );
      sendUpdate({ sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'ONCE:' + JSON.stringify(resp.result) } });
      writeMsg({ jsonrpc: '2.0', id, result: { stopReason: 'end_turn' } });
      return;
    }
    if (text === 'PERM_ALLOW_ALWAYS_ONLY') {
      const resp = await sendServerRequest(
        'session/request_permission',
        {
          sessionId,
          toolCall: { toolCallId: 'tc-2', name: 'run_command', title: 'Run echo 2', kind: 'execute', args: { CommandLine: 'echo 2' } },
          options: [
            { optionId: 'reject-opt', name: 'Reject', kind: 'reject_once' },
            { optionId: 'always-opt', name: 'Allow always', kind: 'allow_always' },
          ],
        },
        502
      );
      sendUpdate({ sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'ALWAYS:' + JSON.stringify(resp.result) } });
      writeMsg({ jsonrpc: '2.0', id, result: { stopReason: 'end_turn' } });
      return;
    }
    if (text === 'PERM_IN_PLAN_MODE') {
      currentMode = 'plan';
      sendUpdate({ sessionUpdate: 'current_mode_update', currentModeId: 'plan' });
      const resp = await sendServerRequest(
        'session/request_permission',
        {
          sessionId,
          toolCall: { toolCallId: 'tc-3', name: 'run_command', title: 'Plan guarded cmd', kind: 'execute', args: { CommandLine: 'echo plan' } },
          options: [
            { optionId: 'once-opt', name: 'Allow once', kind: 'allow_once' },
            { optionId: 'reject-opt', name: 'Reject', kind: 'reject_once' },
          ],
        },
        503
      );
      sendUpdate({ sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'PLAN:' + JSON.stringify(resp.result) } });
      writeMsg({ jsonrpc: '2.0', id, result: { stopReason: 'end_turn' } });
      return;
    }
    sendUpdate({ sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: 'ECHO:' + text } });
    writeMsg({ jsonrpc: '2.0', id, result: { stopReason: 'end_turn' } });
  }
});
"#;
    std::fs::write(&script_path, mock_script).unwrap();

    let script_c = script_path.clone();
    let ws_c = workspace.clone();
    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let cfg = AgyLaunchConfig {
            program: PathBuf::from("node"),
            args: vec![script_c.to_string_lossy().into_owned()],
            cwd: Some(req.cwd.as_deref().unwrap_or(&ws_c).to_path_buf()),
            env: Vec::new(),
        }
        .with_skip_permissions(req.require_skip_permissions);
        AgyClient::spawn(&cfg)
    });

    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path,
        CoreRuntimeConfig::default(),
        None,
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
            title: "WO-089 Auto Answer Test".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    let thread_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::ThreadCreated { thread, .. } => thread.id,
        other => panic!("expected ThreadCreated, got {other:?}"),
    };

    // Enable `dangerously-skip-permissions` so client launches with `--dangerously-skip-permissions`.
    handle
        .try_send(UiCommand::SetAgySessionMode {
            thread_id: thread_id.clone(),
            mode_id: AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS.into(),
        })
        .unwrap();
    let dl = Instant::now() + Duration::from_secs(10);
    while Instant::now() < dl {
        if let CoreEvent::SessionModeUpdated {
            thread_id: t,
            mode_id,
        } = wait_event(&handle, &mut guard).event
            && t == thread_id
            && mode_id == AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS
        {
            break;
        }
    }

    // 1. Confirmed full-access (ACP mode = default): prefers first `allow_once` with NO approval card.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(thread_id.clone()),
            content: "PERM_ALLOW_ONCE".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut reply_once = String::new();
    let dl = Instant::now() + Duration::from_secs(10);
    while Instant::now() < dl {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::InteractionRequested { updated_thread, .. }
                if updated_thread.id == thread_id =>
            {
                panic!("full-access must auto-answer allow_once without surfacing approval card");
            }
            CoreEvent::TranscriptItemUpserted {
                thread_id: t,
                item,
            } if t == thread_id => {
                if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                    reply_once = content;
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
        reply_once.contains(r#""outcome":"selected""#) && reply_once.contains(r#""optionId":"once-opt""#),
        "expected allow_once auto-answer, got: {reply_once}"
    );

    // 2. Confirmed full-access without `allow_once`: falls back to first `allow_always` with NO card.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(thread_id.clone()),
            content: "PERM_ALLOW_ALWAYS_ONLY".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut reply_always = String::new();
    let dl = Instant::now() + Duration::from_secs(10);
    while Instant::now() < dl {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::InteractionRequested { updated_thread, .. }
                if updated_thread.id == thread_id =>
            {
                panic!("full-access must auto-answer allow_always fallback without approval card");
            }
            CoreEvent::TranscriptItemUpserted {
                thread_id: t,
                item,
            } if t == thread_id => {
                if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                    reply_always = content;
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
        reply_always.contains(r#""outcome":"selected""#)
            && reply_always.contains(r#""optionId":"always-opt""#),
        "expected allow_always fallback auto-answer, got: {reply_always}"
    );

    // 3. ACP transitions to `plan` mode on the same skip-launched client: MUST NOT auto-answer!
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(thread_id.clone()),
            content: "PERM_IN_PLAN_MODE".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut saw_plan_card = false;
    let mut reply_plan = String::new();
    let dl = Instant::now() + Duration::from_secs(10);
    while Instant::now() < dl {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::InteractionRequested {
                updated_thread,
                item,
            } if updated_thread.id == thread_id => {
                saw_plan_card = true;
                if let TranscriptItem::Interaction { card, .. } = item.item {
                    handle
                        .try_send(UiCommand::ResolveApproval {
                            thread_id: thread_id.clone(),
                            interaction_id: card.id,
                            approved: false,
                            note: Some("plan mode requires human approval".into()),
                        })
                        .unwrap();
                }
            }
            CoreEvent::TranscriptItemUpserted {
                thread_id: t,
                item,
            } if t == thread_id => {
                if let TranscriptItem::AssistantMessage { content, .. } = item.item {
                    reply_plan = content;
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
        saw_plan_card,
        "plan mode must NEVER auto-approve permission requests"
    );
    assert!(
        reply_plan.contains(r#""optionId":"reject-opt""#),
        "plan mode manual rejection must reach ACP, got: {reply_plan}"
    );

    // 4. Switch to `default` (non-skip): MUST surface manual approval card.
    handle
        .try_send(UiCommand::SetAgySessionMode {
            thread_id: thread_id.clone(),
            mode_id: AGY_MODE_DEFAULT.into(),
        })
        .unwrap();
    let dl = Instant::now() + Duration::from_secs(10);
    while Instant::now() < dl {
        if let CoreEvent::SessionModeUpdated {
            thread_id: t,
            mode_id,
        } = wait_event(&handle, &mut guard).event
            && t == thread_id
            && mode_id == AGY_MODE_DEFAULT
        {
            break;
        }
    }
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(thread_id.clone()),
            content: "PERM_ALLOW_ONCE".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut saw_default_card = false;
    let dl = Instant::now() + Duration::from_secs(10);
    while Instant::now() < dl {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::InteractionRequested {
                updated_thread,
                item,
            } if updated_thread.id == thread_id => {
                saw_default_card = true;
                if let TranscriptItem::Interaction { card, .. } = item.item {
                    handle
                        .try_send(UiCommand::ResolveApproval {
                            thread_id: thread_id.clone(),
                            interaction_id: card.id,
                            approved: true,
                            note: None,
                        })
                        .unwrap();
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
        saw_default_card,
        "non-skip default mode must surface manual approval card"
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo089_should_auto_answer_blocks_when_acp_reported_mode_is_plan_even_if_db_is_skip() {
    use crate::harness::agy::AgyLaunchConfig;
    use crate::model::{AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS, AGY_MODE_DEFAULT, AGY_MODE_PLAN};

    let (mut worker, thread, now) = agy_worker_with_active_turn();
    worker
        .db
        .update_thread_permission_mode(&thread.id, Some(AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS), now)
        .unwrap();
    worker.agy_current_modes.insert(
        thread.id.clone(),
        AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS.to_string(),
    );

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo089-plan-guard-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let script_path = dir.join("noop-agy.cjs");
    std::fs::write(
        &script_path,
        "process.stdin.resume(); process.stdin.on('end', () => process.exit(0));",
    )
    .unwrap();
    let cfg = AgyLaunchConfig {
        program: PathBuf::from("node"),
        args: vec![script_path.to_string_lossy().into_owned()],
        cwd: Some(dir.clone()),
        env: Vec::new(),
    }
    .with_skip_permissions(true);
    let client = AgyClient::spawn(&cfg).expect("spawn noop agy");
    assert!(client.launched_with_skip_permissions());

    client.set_acp_reported_mode(Some(AGY_MODE_DEFAULT));
    worker.agy_clients.insert(thread.id.clone(), client);
    assert!(
        worker.should_auto_answer_agy_permission(&thread.id),
        "skip client + persisted skip + ACP default must allow auto-answer"
    );

    worker
        .agy_clients
        .get(&thread.id)
        .unwrap()
        .set_acp_reported_mode(Some(AGY_MODE_PLAN));
    assert!(
        !worker.should_auto_answer_agy_permission(&thread.id),
        "ACP reported mode `plan` must block auto-answer even when DB is still skip"
    );

    if let Some(mut c) = worker.agy_clients.remove(&thread.id) {
        let _ = c.shutdown(Duration::from_secs(2));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo_115_compact_empty_end_turn_emits_system_notice_receipt() {
    assert!(CoreWorker::is_compact_slash_prompt("/compact"));
    assert!(CoreWorker::is_compact_slash_prompt("  /compact 保留核心上下文"));
    assert!(CoreWorker::is_compact_slash_prompt("/COMPACT"));
    assert!(!CoreWorker::is_compact_slash_prompt("/compaction"));
    assert!(!CoreWorker::is_compact_slash_prompt("请执行 /compact"));

    // 1. `/compact` turn completing with `end_turn`, no error, and no assistant body -> emits SystemNotice.
    let (mut worker, thread, _) = agy_worker_with_active_turn();
    worker
        .active_agy_turns
        .get_mut(&thread.id)
        .unwrap()
        .prompt_is_compact = true;
    complete_agy_prompt(&mut worker, &thread.id);

    let page = worker.db.load_transcript_tail(&thread.id, 20).unwrap();
    let notices: Vec<&str> = page
        .items
        .iter()
        .filter_map(|it| match &it.item {
            TranscriptItem::SystemNotice { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        notices.iter().any(|m| m.contains("上下文压缩已完成")),
        "empty /compact end_turn must persist a completion SystemNotice, got {notices:?}"
    );

    // 2. `/compact` turn that already produced assistant text -> does NOT emit duplicate SystemNotice.
    let (mut worker2, thread2, _) = agy_worker_with_active_turn();
    {
        let turn = worker2.active_agy_turns.get_mut(&thread2.id).unwrap();
        turn.prompt_is_compact = true;
        turn.emitted_assistant_text = true;
    }
    complete_agy_prompt(&mut worker2, &thread2.id);

    let page2 = worker2.db.load_transcript_tail(&thread2.id, 20).unwrap();
    let notices2: Vec<&str> = page2
        .items
        .iter()
        .filter_map(|it| match &it.item {
            TranscriptItem::SystemNotice { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        !notices2.iter().any(|m| m.contains("上下文压缩已完成")),
        "non-empty /compact turn must not duplicate completion SystemNotice"
    );
}
