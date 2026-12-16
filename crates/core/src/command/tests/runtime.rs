use super::super::*;
use super::wait_event;
use crate::model::{InteractionResolution, PayloadBlobKind, PayloadSliceRange, WorkbenchStore};

#[test]
fn event_seq_guard_strictly_rejects_zero_duplicate_and_out_of_order_events() {
    let mut guard = EventSeqGuard::new();
    assert_eq!(guard.last_applied_seq(), 0);
    assert_eq!(guard.dropped_out_of_order(), 0);

    // seq == 0 is invalid and rejected.
    assert!(
        guard
            .accept(SequencedEvent {
                seq: 0,
                event: CoreEvent::ShutdownComplete,
            })
            .is_none()
    );
    assert_eq!(guard.dropped_out_of_order(), 1);

    // Strictly increasing sequence numbers are accepted.
    let ev1 = guard
        .accept(SequencedEvent {
            seq: 1,
            event: CoreEvent::DraftSaved {
                draft_key: String::new(),
                version: 1,
                saved_len: 3,
                applied: true,
            },
        })
        .expect("seq 1 accepted");
    assert_eq!(ev1.seq, 1);
    assert_eq!(guard.last_applied_seq(), 1);

    let ev5 = guard
        .accept(SequencedEvent {
            seq: 5,
            event: CoreEvent::DraftSaved {
                draft_key: String::new(),
                version: 2,
                saved_len: 8,
                applied: true,
            },
        })
        .expect("seq 5 accepted");
    assert_eq!(ev5.seq, 5);
    assert_eq!(guard.last_applied_seq(), 5);

    // Duplicate (5) and out-of-order (3, 4) are strictly rejected and counted.
    for stale in [5, 3, 4, 1] {
        assert!(
            guard
                .accept(SequencedEvent {
                    seq: stale,
                    event: CoreEvent::ShutdownComplete,
                })
                .is_none()
        );
    }
    assert_eq!(guard.last_applied_seq(), 5);
    assert_eq!(guard.dropped_out_of_order(), 5);

    // Subsequent higher seq (6) resumes cleanly.
    assert!(guard.accept_seq(6));
    assert_eq!(guard.last_applied_seq(), 6);
    assert_eq!(guard.dropped_out_of_order(), 5);
}

#[test]
fn bounded_command_channel_returns_backpressure_and_coalesces_draft_saves() {
    let (tx, rx) = flume::bounded::<UiCommand>(2);
    let shared = Arc::new(SharedChannelState::default());
    let sender = CoreCommandSender::new(tx, 2, Arc::clone(&shared));

    // Fill the bounded capacity of 2.
    assert_eq!(
        sender
            .try_send(UiCommand::LoadInitialState {
                thread_page_size: 20,
            })
            .unwrap(),
        SendDisposition::Queued
    );
    assert_eq!(
        sender
            .try_send(UiCommand::SearchThreads {
                query: "codex".into(),
                inbox_only: false,
                page: 0,
                page_size: 20,
            })
            .unwrap(),
        SendDisposition::Queued
    );

    // Non-collapsible command when full returns explicit Backpressure (never blocks).
    let err = sender
        .try_send(UiCommand::SelectThread {
            thread_id: "thr-1".into(),
            tail_limit: 40,
        })
        .unwrap_err();
    assert!(matches!(
        err,
        CommandSendError::Backpressure { capacity: 2, .. }
    ));
    assert_eq!(sender.metrics().backpressure_rejections, 1);

    // Collapsible SaveDraft commands coalesce into the highest-version map per key.
    assert_eq!(
        sender
            .try_send(UiCommand::SaveDraft {
                payload: DraftPayload {
                    draft_key: "thr-1".into(),
                    text: "draft v1".into(),
                    references: Vec::new(),
                    annotations: Vec::new(),
                    version: 1,
                },
            })
            .unwrap(),
        SendDisposition::Coalesced
    );
    assert_eq!(
        sender
            .try_send(UiCommand::SaveDraft {
                payload: DraftPayload {
                    draft_key: "thr-1".into(),
                    text: "draft v2 final".into(),
                    references: Vec::new(),
                    annotations: Vec::new(),
                    version: 2,
                },
            })
            .unwrap(),
        SendDisposition::Coalesced
    );
    // Stale version (v1) arriving later MUST NOT overwrite v2 in the coalesced slot.
    assert_eq!(
        sender
            .try_send(UiCommand::SaveDraft {
                payload: DraftPayload {
                    draft_key: "thr-1".into(),
                    text: "stale v1 overwrite".into(),
                    references: Vec::new(),
                    annotations: Vec::new(),
                    version: 1,
                },
            })
            .unwrap(),
        SendDisposition::Coalesced
    );
    assert_eq!(sender.metrics().coalesced_drafts, 3);

    let coalesced = shared.take_coalesced_drafts();
    assert_eq!(coalesced.len(), 1);
    assert_eq!(
        coalesced.get("thr-1").map(|d| (d.text.as_str(), d.version)),
        Some(("draft v2 final", 2))
    );

    // Dropping receiver reports clean Disconnected error.
    drop(rx);
    assert_eq!(
        sender.try_send(UiCommand::Shutdown),
        Err(CommandSendError::Disconnected)
    );
}

#[test]
fn core_runtime_round_trip_persists_across_restart_and_evicts_cached_threads_on_switch() {
    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-runtime-test-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let db_path = dir.join("workbench.db");

    let (thread_a_id, thread_b_id) = {
        let handle = CoreRuntime::spawn_file(db_path.clone(), CoreRuntimeConfig::default());
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: r"D:\Projects\runtime-demo".into(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, .. } => project.id,
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        // Create thread A with native session ID and 45 messages + 1 large blob.
        handle
            .try_send(UiCommand::CreateThread {
                workspace_id: ws_id.clone(),
                title: "线程 A：SQLite 分页与大输出".into(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-5.3-codex".into()),
                thinking_level: Some(ThinkingLevel::High),
                native_session_id: Some("codex-native-A".into()),
            })
            .unwrap();
        let thr_a = match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadCreated { thread, .. } => thread.id,
            other => panic!("expected ThreadCreated, got {other:?}"),
        };

        for i in 1..=45 {
            handle
                .try_send(UiCommand::AppendTranscriptItem {
                    thread_id: thr_a.clone(),
                    item: Box::new(TranscriptItem::user(
                        format!("a-msg-{i:02}"),
                        format!("线程 A 第 {i} 条历史消息"),
                        "12:00",
                    )),
                })
                .unwrap();
            match wait_event(&handle, &mut guard).event {
                CoreEvent::TranscriptItemAppended { .. } => {}
                other => panic!("expected TranscriptItemAppended, got {other:?}"),
            }
        }

        handle
            .try_send(UiCommand::PutPayloadBlob {
                thread_id: thr_a.clone(),
                item_id: "blob-diff-a".into(),
                kind: PayloadBlobKind::UnifiedDiff,
                content: "line0\nline1\nline2\nline3\nline4".into(),
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PayloadBlobStored { meta } => assert_eq!(meta.line_count, 5),
            other => panic!("expected PayloadBlobStored, got {other:?}"),
        }

        handle
            .try_send(UiCommand::SaveDraft {
                payload: DraftPayload {
                    draft_key: thr_a.clone(),
                    text: "线程 A 的持久化草稿".into(),
                    references: Vec::new(),
                    annotations: Vec::new(),
                    version: 1,
                },
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::DraftSaved { saved_len, .. } => assert!(saved_len > 0),
            other => panic!("expected DraftSaved, got {other:?}"),
        }

        // Create thread B via SubmitPrompt from empty state.
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: None,
                content: "线程 B：验证切线程释放缓存".into(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-5.2-codex".into()),
                thinking_level: Some(ThinkingLevel::Medium),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let thr_b = match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted {
                thread,
                created_new_thread,
                ..
            } => {
                assert!(created_new_thread);
                thread.id
            }
            other => panic!("expected PromptSubmitted, got {other:?}"),
        };

        assert!(guard.last_applied_seq() >= 50);
        assert_eq!(guard.dropped_out_of_order(), 0);

        handle.shutdown();
        (thr_a, thr_b)
    };

    // Re-open the exact same DB file in a fresh CoreRuntime and drive a WorkbenchStore.
    {
        let handle = CoreRuntime::spawn_file(db_path.clone(), CoreRuntimeConfig::default());
        let mut guard = EventSeqGuard::new();
        let mut store = WorkbenchStore::empty_for_persistence();

        handle
            .try_send(UiCommand::LoadInitialState {
                thread_page_size: 20,
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::InitialStateLoaded(snap) => store.apply_initial_snapshot(snap),
            other => panic!("expected InitialStateLoaded, got {other:?}"),
        }

        assert_eq!(store.workspaces.len(), 1);
        assert_eq!(store.threads.len(), 2);
        // Zero transcripts resident immediately after cold start.
        assert!(store.threads.iter().all(|t| t.transcript.is_empty()));
        assert_eq!(
            store.draft_for(Some(&thread_a_id)),
            "线程 A 的持久化草稿"
        );

        // Select thread A -> loads tail 40 of 45 items (seq 6..=45) with has_older_history = true.
        handle
            .try_send(UiCommand::SelectThread {
                thread_id: thread_a_id.clone(),
                tail_limit: 40,
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadSelected {
                thread,
                tail_page,
                draft,
            } => {
                assert_eq!(thread.native_session_id.as_deref(), Some("codex-native-A"));
                assert_eq!(tail_page.items.len(), 40);
                assert!(tail_page.has_more);
                store.apply_thread_tail_page(thread, tail_page, draft);
            }
            other => panic!("expected ThreadSelected, got {other:?}"),
        }
        assert_eq!(store.active_thread().unwrap().transcript.len(), 40);
        let before_seq = store.active_thread().unwrap().earliest_loaded_seq.unwrap();
        assert_eq!(before_seq, 6);

        // Load older page (seq 1..=5).
        handle
            .try_send(UiCommand::LoadOlderTranscriptPage {
                thread_id: thread_a_id.clone(),
                before_seq,
                limit: 40,
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::OlderTranscriptPageLoaded(page) => {
                assert_eq!(page.items.len(), 5);
                assert!(!page.has_more);
                assert_eq!(store.apply_older_transcript_page(page), 5);
            }
            other => panic!("expected OlderTranscriptPageLoaded, got {other:?}"),
        }
        assert_eq!(store.active_thread().unwrap().transcript.len(), 45);

        // Load payload chunk on demand.
        handle
            .try_send(UiCommand::LoadPayloadChunk {
                thread_id: thread_a_id.clone(),
                item_id: "blob-diff-a".into(),
                range: PayloadSliceRange::Lines {
                    start_line: 1,
                    line_count: 2,
                },
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PayloadChunkLoaded(slice) => {
                assert_eq!(slice.content, "line1\nline2");
                store.apply_payload_slice(slice);
            }
            other => panic!("expected PayloadChunkLoaded, got {other:?}"),
        }
        assert!(store.payload_slices.contains_key("blob-diff-a"));

        // Switch to thread B -> thread A's 45-item transcript and payload slice cache are evicted!
        handle
            .try_send(UiCommand::SelectThread {
                thread_id: thread_b_id.clone(),
                tail_limit: 40,
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadSelected {
                thread,
                tail_page,
                draft,
            } => {
                let evicted = store.apply_thread_tail_page(thread, tail_page, draft);
                assert_eq!(evicted.evicted_threads, 1);
                assert_eq!(evicted.evicted_items, 45);
                assert_eq!(evicted.evicted_payload_slices, 1);
            }
            other => panic!("expected ThreadSelected for B, got {other:?}"),
        }

        let thread_a = store.threads.iter().find(|t| t.id == thread_a_id).unwrap();
        assert!(thread_a.transcript.is_empty());
        assert!(!thread_a.transcript_loaded);
        assert_eq!(thread_a.total_transcript_items, 45);
        assert!(store.payload_slices.is_empty());

        // Switching back to thread A reloads its tail page cleanly from SQLite.
        handle
            .try_send(UiCommand::SelectThread {
                thread_id: thread_a_id.clone(),
                tail_limit: 40,
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadSelected {
                thread,
                tail_page,
                draft,
            } => {
                store.apply_thread_tail_page(thread, tail_page, draft);
            }
            other => panic!("expected reload ThreadSelected for A, got {other:?}"),
        }
        assert_eq!(store.active_thread().unwrap().transcript.len(), 40);
        assert_eq!(store.draft_for(Some(&thread_a_id)), "线程 A 的持久化草稿");

        handle.shutdown();
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn core_runtime_persists_interaction_resolution_stop_turn_and_config_across_restart() {
    use crate::model::{
        ApprovalDetail, ApprovalTargetKind, InteractionCard, InteractionPayload,
        PendingInteractionKind, PendingInteractionRef, ThreadRunState, ToolCallRecord,
        ToolPayload, ToolStatus,
    };
    use crate::theme::ToolCategory;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-runtime-interactions-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let db_path = dir.join("workbench.db");

    // Seed a thread with a running tool and a pending approval card directly in SQLite.
    let thread_id = {
        let mut db = WorkbenchDb::open(&db_path).unwrap();
        let now = unix_epoch_ms();
        let ws = db
            .open_or_create_project(r"D:\Projects\approval-persist", now)
            .unwrap();
        let mut thr = db
            .create_thread(
                &ws.id,
                "审批与停止回合持久化校验",
                HarnessKind::Codex,
                Some("gpt-5.3-codex"),
                Some(ThinkingLevel::High),
                None,
                now,
            )
            .unwrap();
        thr.state = ThreadRunState::NeedsAttention;
        thr.pending_interactions.push(PendingInteractionRef {
            id: "req-cmd-1".into(),
            kind: PendingInteractionKind::Approval,
            summary: "批准执行 cargo test".into(),
        });
        db.upsert_thread(&thr, now).unwrap();

        db.append_transcript_item(
            &thr.id,
            &TranscriptItem::tool_call(ToolCallRecord {
                id: "tool-run-1".into(),
                category: ToolCategory::Exec,
                tool_name: "bash".into(),
                summary: "cargo test --workspace".into(),
                status: ToolStatus::Running,
                line_count: None,
                duration_ms: None,
                payload: ToolPayload::Command {
                    command: "cargo test --workspace".into(),
                    output: "running...".into(),
                    exit_code: None,
                    cwd: None,
                },
                expanded: false,
            }),
            now + 10,
        )
        .unwrap();
        db.append_transcript_item(
            &thr.id,
            &TranscriptItem::interaction(
                "item-int-1",
                InteractionCard {
                    id: "req-cmd-1".into(),
                    related_tool_id: Some("tool-run-1".into()),
                    title: "执行命令审批".into(),
                    summary: "批准执行 cargo test".into(),
                    payload: InteractionPayload::Approval(ApprovalDetail {
                        target: ApprovalTargetKind::Command,
                        command: Some("cargo test".into()),
                        cwd: None,
                        diff_files: Vec::new(),
                        reason: None,
                    }),
                    resolution: None,
                },
            ),
            now + 20,
        )
        .unwrap();
        thr.id
    };

    // Drive mutations through CoreRuntime.
    {
        let handle = CoreRuntime::spawn_file(db_path.clone(), CoreRuntimeConfig::default());
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::UpdateThreadConfig {
                thread_id: thread_id.clone(),
                model_id: Some("o4-mini".into()),
                thinking_level: Some(ThinkingLevel::Low),
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadConfigUpdated {
                model_id,
                thinking_level,
                ..
            } => {
                assert_eq!(model_id.as_deref(), Some("o4-mini"));
                assert_eq!(thinking_level, Some(ThinkingLevel::Low));
            }
            other => panic!("expected ThreadConfigUpdated, got {other:?}"),
        }

        handle
            .try_send(UiCommand::UpdateNativeSessionId {
                thread_id: thread_id.clone(),
                native_session_id: Some("codex-session-xyz".into()),
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::NativeSessionUpdated {
                native_session_id, ..
            } => assert_eq!(native_session_id.as_deref(), Some("codex-session-xyz")),
            other => panic!("expected NativeSessionUpdated, got {other:?}"),
        }

        handle
            .try_send(UiCommand::ResolveApproval {
                thread_id: thread_id.clone(),
                interaction_id: "req-cmd-1".into(),
                approved: true,
                note: Some("允许本地单测".into()),
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::InteractionResolved {
                updated_thread,
                resolution,
                ..
            } => {
                assert!(updated_thread.pending_interactions.is_empty());
                assert!(updated_thread.state.is_running());
                assert_eq!(
                    resolution,
                    InteractionResolution::Approved {
                        note: Some("允许本地单测".into())
                    }
                );
            }
            other => panic!("expected InteractionResolved, got {other:?}"),
        }

        // Now stop the running turn -> settles running tool & appends SystemNotice audit row.
        handle
            .try_send(UiCommand::StopTurn {
                thread_id: thread_id.clone(),
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::TurnStopped {
                updated_thread,
                notice_item,
                ..
            } => {
                assert_eq!(updated_thread.state, ThreadRunState::Idle);
                assert!(matches!(
                    notice_item.item,
                    TranscriptItem::SystemNotice { .. }
                ));
            }
            other => panic!("expected TurnStopped, got {other:?}"),
        }

        handle.shutdown();
    }

    // Reopen DB from disk and verify everything survived cleanly.
    {
        let db = WorkbenchDb::open(&db_path).unwrap();
        let meta = db
            .get_thread_metadata(&thread_id, unix_epoch_ms())
            .unwrap()
            .expect("thread exists");
        assert_eq!(meta.model_id.as_deref(), Some("o4-mini"));
        assert_eq!(meta.thinking_level, Some(ThinkingLevel::Low));
        assert_eq!(
            meta.native_session_id.as_deref(),
            Some("codex-session-xyz")
        );
        assert!(meta.pending_interactions.is_empty());
        assert_eq!(meta.state, ThreadRunState::Idle);

        let tail = db.load_transcript_tail(&thread_id, 40).unwrap();
        assert_eq!(tail.items.len(), 3);
        assert!(matches!(
            tail.items[0].item,
            TranscriptItem::ToolCall(ref rec) if rec.status == ToolStatus::Failed
        ));
        assert!(matches!(
            tail.items[1].item,
            TranscriptItem::Interaction { ref card, .. } if card.is_resolved()
        ));
        assert!(matches!(
            tail.items[2].item,
            TranscriptItem::SystemNotice { .. }
        ));

        let journal = db
            .read_journal_events(Some(&thread_id), 0, 20)
            .unwrap();
        assert_eq!(journal.len(), 2);
        assert_eq!(journal[0].event_type, "interaction.resolved");
        assert_eq!(journal[1].event_type, "turn.stopped");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo_031_pi_and_agy_inject_native_workbench_instructions_without_polluting_transcript() {
    use crate::harness::agy::test_fixture::create_fake_agy_launch_config;
    use crate::harness::pi::test_fixture::create_fake_pi_launch_config;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo031-transcript-purity-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-wo031");
    let pi_dir = dir.join("pi-state");
    let agy_dir = dir.join("agy-state");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");

    let (pi_cfg, pi_wire_log) = create_fake_pi_launch_config(&pi_dir, &workspace, None, false);
    let (agy_cfg, agy_wire_log) = create_fake_agy_launch_config(&agy_dir, &workspace, false);
    let expected_instructions = workbench_cli_system_instructions();

    let runtime_cfg = CoreRuntimeConfig::default()
        .with_pi_launch(pi_cfg)
        .with_agy_launch(agy_cfg.clone());
    let handle = CoreRuntime::spawn_file(db_path.clone(), runtime_cfg);
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: workspace.to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_id = loop {
        if let CoreEvent::WorkspaceOpened { project, .. } =
            wait_event(&handle, &mut guard).event
        {
            break project.id;
        }
    };

    // 1. Pi thread: verify --append-system-prompt reaches child process and transcript stays clean.
    let pi_user_prompt = "出一道高二物理题，然后委派一个子代理去做";
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: pi_user_prompt.to_string(),
            harness: HarnessKind::Pi,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut pi_tid = String::new();
    let pi_deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < pi_deadline {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. }
                if thread.harness == HarnessKind::Pi =>
            {
                pi_tid = thread.id;
            }
            CoreEvent::ThreadStateUpdated {
                thread_id,
                state: ThreadRunState::Completed,
                ..
            } if !pi_tid.is_empty() && thread_id == pi_tid => break,
            _ => {}
        }
    }
    assert!(!pi_tid.is_empty(), "Pi thread should be created");

    let pi_log = std::fs::read_to_string(&pi_wire_log).expect("read pi wire log");
    let pi_startup_prompts: Vec<String> = pi_log
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|v| v.get("event").and_then(|e| e.as_str()) == Some("startup"))
        .flat_map(|v| {
            v.get("appendSystemPrompts")
                .and_then(|arr| arr.as_array())
                .cloned()
                .unwrap_or_default()
        })
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    assert_eq!(
        pi_startup_prompts,
        vec![expected_instructions.to_string()],
        "Pi subprocess must receive native workbench --append-system-prompt verbatim"
    );

    // 2. agy thread: verify session/new sends _meta.antigravity.systemPrompt.append
    //    while session/prompt and SQLite transcript contain only the clean user input.
    let agy_user_prompt = "请帮我委派一个子会话检查测试结果";
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: agy_user_prompt.to_string(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut agy_tid = String::new();
    let agy_deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < agy_deadline {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. }
                if thread.harness == HarnessKind::Agy =>
            {
                agy_tid = thread.id;
            }
            CoreEvent::ThreadStateUpdated {
                thread_id,
                state: ThreadRunState::Completed,
                ..
            } if !agy_tid.is_empty() && thread_id == agy_tid => break,
            _ => {}
        }
    }
    assert!(!agy_tid.is_empty(), "agy thread should be created");

    handle.shutdown_sync();

    // Cold-resume agy thread to confirm session/load ALSO carries _meta.antigravity.systemPrompt.append.
    let handle2 = CoreRuntime::spawn_file(
        db_path.clone(),
        CoreRuntimeConfig::default().with_agy_launch(agy_cfg),
    );
    let mut guard2 = EventSeqGuard::new();
    let agy_followup_prompt = "继续汇报子会话进度";
    handle2
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(agy_tid.clone()),
            content: agy_followup_prompt.to_string(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let resume_deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < resume_deadline {
        if let CoreEvent::ThreadStateUpdated {
            thread_id,
            state: ThreadRunState::Completed,
            ..
        } = wait_event(&handle2, &mut guard2).event
            && thread_id == agy_tid
        {
            break;
        }
    }
    handle2.shutdown_sync();

    let agy_log = std::fs::read_to_string(&agy_wire_log).expect("read agy wire log");
    let agy_frames: Vec<serde_json::Value> = agy_log
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|v| v.get("event").and_then(|e| e.as_str()) == Some("recv"))
        .filter_map(|v| v.get("msg").cloned())
        .collect();

    let session_new_append = agy_frames
        .iter()
        .find(|m| m.get("method").and_then(|x| x.as_str()) == Some("session/new"))
        .and_then(|m| {
            m.pointer("/params/_meta/antigravity/systemPrompt/append")
                .and_then(|s| s.as_str())
        });
    assert_eq!(
        session_new_append,
        Some(expected_instructions),
        "agy session/new must inject native workbench instructions via _meta.antigravity.systemPrompt.append"
    );

    let session_load_append = agy_frames
        .iter()
        .find(|m| m.get("method").and_then(|x| x.as_str()) == Some("session/load"))
        .and_then(|m| {
            m.pointer("/params/_meta/antigravity/systemPrompt/append")
                .and_then(|s| s.as_str())
        });
    assert_eq!(
        session_load_append,
        Some(expected_instructions),
        "agy session/load must inject native workbench instructions via _meta.antigravity.systemPrompt.append"
    );

    let agy_prompt_texts: Vec<String> = agy_frames
        .iter()
        .filter(|m| m.get("method").and_then(|x| x.as_str()) == Some("session/prompt"))
        .filter_map(|m| {
            m.pointer("/params/prompt/0/text")
                .and_then(|s| s.as_str())
                .map(str::to_string)
        })
        .collect();
    assert_eq!(
        agy_prompt_texts,
        vec![
            agy_user_prompt.to_string(),
            agy_followup_prompt.to_string(),
        ],
        "agy session/prompt must send clean user prompt text without embedded system instructions"
    );

    // 3. Verify SQLite transcript_items remain 100% pure for both Pi and agy.
    let db = WorkbenchDb::open(&db_path).expect("reopen workbench.db");
    let pi_user_messages: Vec<String> = db
        .load_transcript_tail(&pi_tid, 20)
        .unwrap()
        .items
        .into_iter()
        .filter_map(|row| match row.item {
            TranscriptItem::UserMessage { content, .. } => Some(content),
            _ => None,
        })
        .collect();
    assert_eq!(
        pi_user_messages,
        vec![pi_user_prompt.to_string()],
        "Pi SQLite transcript_items must contain only clean user input"
    );

    let agy_user_messages: Vec<String> = db
        .load_transcript_tail(&agy_tid, 20)
        .unwrap()
        .items
        .into_iter()
        .filter_map(|row| match row.item {
            TranscriptItem::UserMessage { content, .. } => Some(content),
            _ => None,
        })
        .collect();
    assert_eq!(
        agy_user_messages,
        vec![
            agy_user_prompt.to_string(),
            agy_followup_prompt.to_string(),
        ],
        "agy SQLite transcript_items must contain only clean user input"
    );

    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo_032_submit_prompt_persists_and_emits_user_references_with_clean_content() {
    use crate::harness::pi::test_fixture::create_fake_pi_launch_config;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo032-submit-refs-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let db_path = dir.join("workbench.db");
    let ws_path = dir.join("workspace");
    std::fs::create_dir_all(&ws_path).expect("create workspace dir");
    let (pi_cfg, pi_log) =
        create_fake_pi_launch_config(&dir.join("pi-fixture"), &ws_path, None, false);

    let config = CoreRuntimeConfig::default()
        .with_pi_launch(pi_cfg)
        .with_pi_idle_reclaim_timeout(None)
        .with_control_pipe(false);
    let runtime = CoreRuntime::spawn_file(db_path.clone(), config);
    let mut guard = EventSeqGuard::default();

    runtime
        .try_send(UiCommand::OpenWorkspace {
            path: ws_path.to_string_lossy().to_string(),
        })
        .unwrap();
    let workspace_id = loop {
        if let CoreEvent::WorkspaceOpened { project, .. } =
            wait_event(&runtime, &mut guard).event
        {
            break project.id;
        }
    };

    let ref_pi = ThreadReference::local("thr-physics-1", "出一道高二物理题", HarnessKind::Pi);
    let ref_remote =
        ThreadReference::remote("wb-office-01", "rthr-42", "远端代码审查记录", HarnessKind::Codex);

    // 1. Submit new thread with two references.
    runtime
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: workspace_id.clone(),
            thread_id: None,
            content: "总结会话".into(),
            harness: HarnessKind::Pi,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::user(None, 1),
            references: vec![ref_pi.clone(), ref_remote.clone()],
        })
        .unwrap();

    let (thread_id, emitted_first) = loop {
        if let CoreEvent::PromptSubmitted {
            thread,
            user_item,
            created_new_thread,
            ..
        } = wait_event(&runtime, &mut guard).event
        {
            assert!(created_new_thread);
            break (thread.id, user_item);
        }
    };
    match &emitted_first.item {
        TranscriptItem::UserMessage {
            content,
            references,
            ..
        } => {
            assert_eq!(content, "总结会话");
            assert!(!content.contains("thread://"));
            assert_eq!(references, &vec![ref_pi.clone(), ref_remote.clone()]);
        }
        other => panic!("expected UserMessage, got {other:?}"),
    }

    // Wait for first turn to complete before sending follow-up.
    loop {
        if let CoreEvent::ThreadStateUpdated {
            thread_id: tid,
            state: ThreadRunState::Completed,
            ..
        } = wait_event(&runtime, &mut guard).event
            && tid == thread_id
        {
            break;
        }
    }

    // 2. Follow-up turn on the same thread carrying one reference.
    runtime
        .try_send(UiCommand::SubmitPrompt {
            workspace_id,
            thread_id: Some(thread_id.clone()),
            content: "继续展开第二步".into(),
            harness: HarnessKind::Pi,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::user(Some(&thread_id), 2),
            references: vec![ref_remote.clone()],
        })
        .unwrap();

    let emitted_second = loop {
        if let CoreEvent::PromptSubmitted {
            thread,
            user_item,
            created_new_thread,
            ..
        } = wait_event(&runtime, &mut guard).event
            && thread.id == thread_id
        {
            assert!(!created_new_thread);
            break user_item;
        }
    };
    match &emitted_second.item {
        TranscriptItem::UserMessage {
            content,
            references,
            ..
        } => {
            assert_eq!(content, "继续展开第二步");
            assert!(!content.contains("thread://"));
            assert_eq!(references, &vec![ref_remote.clone()]);
        }
        other => panic!("expected UserMessage, got {other:?}"),
    }

    loop {
        if let CoreEvent::ThreadStateUpdated {
            thread_id: tid,
            state: ThreadRunState::Completed,
            ..
        } = wait_event(&runtime, &mut guard).event
            && tid == thread_id
        {
            break;
        }
    }

    runtime.shutdown_sync();

    // 3. Harness received formatted reference URIs while SQLite persisted clean text + references.
    let pi_log_text = std::fs::read_to_string(&pi_log).expect("read fake pi log");
    assert!(
        pi_log_text.contains("thread://thr-physics-1"),
        "Pi harness must receive canonical local reference URI"
    );
    assert!(
        pi_log_text.contains("thread://wb-office-01/rthr-42"),
        "Pi harness must receive canonical remote reference URI"
    );

    let db = WorkbenchDb::open(&db_path).expect("reopen sqlite db");
    let user_rows: Vec<(String, Vec<ThreadReference>)> = db
        .load_transcript_tail(&thread_id, 20)
        .unwrap()
        .items
        .into_iter()
        .filter_map(|row| match row.item {
            TranscriptItem::UserMessage {
                content,
                references,
                ..
            } => Some((content, references)),
            _ => None,
        })
        .collect();
    assert_eq!(
        user_rows,
        vec![
            ("总结会话".to_string(), vec![ref_pi, ref_remote.clone()]),
            ("继续展开第二步".to_string(), vec![ref_remote]),
        ]
    );

    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn core_runtime_payload_blob_chunks_are_isolated_by_thread_and_item_id() {
    let handle = CoreRuntime::spawn_in_memory(CoreRuntimeConfig::default());
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: r"D:\WorkSpace\payload-iso".into(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    let mut create_thr = |title: &str| {
        handle
            .try_send(UiCommand::CreateThread {
                workspace_id: ws_id.clone(),
                title: title.into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                native_session_id: None,
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadCreated { thread, .. } => thread.id,
            other => panic!("expected ThreadCreated, got {other:?}"),
        }
    };

    let thr_a = create_thr("原线程");
    let thr_b = create_thr("分叉线程");

    for (tid, content) in [
        (&thr_a, "alpha-0\nalpha-1\nalpha-2"),
        (&thr_b, "beta-0\nbeta-1\nbeta-2\nbeta-3"),
    ] {
        handle
            .try_send(UiCommand::PutPayloadBlob {
                thread_id: tid.clone(),
                item_id: "shared-diff-item".into(),
                kind: PayloadBlobKind::UnifiedDiff,
                content: content.into(),
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PayloadBlobStored { meta } => {
                assert_eq!(meta.thread_id, *tid);
                assert_eq!(meta.item_id, "shared-diff-item");
            }
            other => panic!("expected PayloadBlobStored, got {other:?}"),
        }
    }

    handle
        .try_send(UiCommand::LoadPayloadChunk {
            thread_id: thr_a.clone(),
            item_id: "shared-diff-item".into(),
            range: PayloadSliceRange::Lines {
                start_line: 1,
                line_count: 2,
            },
        })
        .unwrap();
    match wait_event(&handle, &mut guard).event {
        CoreEvent::PayloadChunkLoaded(slice) => {
            assert_eq!(slice.thread_id, thr_a);
            assert_eq!(slice.content, "alpha-1\nalpha-2");
        }
        other => panic!("expected PayloadChunkLoaded for thread A, got {other:?}"),
    }

    handle
        .try_send(UiCommand::LoadPayloadChunk {
            thread_id: thr_b.clone(),
            item_id: "shared-diff-item".into(),
            range: PayloadSliceRange::Lines {
                start_line: 1,
                line_count: 2,
            },
        })
        .unwrap();
    match wait_event(&handle, &mut guard).event {
        CoreEvent::PayloadChunkLoaded(slice) => {
            assert_eq!(slice.thread_id, thr_b);
            assert_eq!(slice.content, "beta-1\nbeta-2");
        }
        other => panic!("expected PayloadChunkLoaded for thread B, got {other:?}"),
    }

    handle.shutdown_sync();
}

#[test]
fn v3_11_submit_annotated_prompt_packs_escaped_harness_prompt_and_keeps_stored_message_clean() {
    use crate::delegation::tools::format_prompt_with_references_and_annotations;
    use crate::model::{DraftAnnotation, ThreadReference};

    let handle = CoreRuntime::spawn_in_memory(CoreRuntimeConfig::default());
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: r"D:\Projects\v3-11-runtime".into(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    handle
        .try_send(UiCommand::CreateThread {
            workspace_id: ws_id.clone(),
            title: "批注打包回归".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: Some(ThinkingLevel::Medium),
            native_session_id: None,
        })
        .unwrap();
    let thread_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::ThreadCreated { thread, .. } => thread.id,
        other => panic!("expected ThreadCreated, got {other:?}"),
    };

    let ann = DraftAnnotation::new(
        "ann-rt-1",
        "msg-a-1",
        0..24,
        "let x = a < b && </quoted_excerpt>;",
        "确认这里不会被注入 </annotation_note>",
    );
    let ref_chip = ThreadReference::local("thr-other", "关联会话", HarnessKind::Codex);

    // Persist draft at v1, then submit via `UiCommand::SubmitAnnotatedPrompt`.
    handle
        .try_send(UiCommand::SaveDraft {
            payload: DraftPayload {
                draft_key: thread_id.clone(),
                text: "请逐点回复".into(),
                references: vec![ref_chip.clone()],
                annotations: vec![ann.clone()],
                version: 1,
            },
        })
        .unwrap();
    assert!(matches!(
        wait_event(&handle, &mut guard).event,
        CoreEvent::DraftSaved { applied: true, .. }
    ));

    handle
        .try_send(UiCommand::SubmitAnnotatedPrompt {
            workspace_id: ws_id,
            thread_id: Some(thread_id.clone()),
            content: "请逐点回复".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: Some(ThinkingLevel::Medium),
            origin: SubmitOrigin::user(Some(&thread_id), 1),
            references: vec![ref_chip.clone()],
            annotations: vec![ann.clone()],
        })
        .unwrap();

    match wait_event(&handle, &mut guard).event {
        CoreEvent::PromptSubmitted { user_item, .. } => match user_item.item {
            TranscriptItem::UserMessage {
                content,
                references,
                annotations,
                ..
            } => {
                assert_eq!(content, "请逐点回复");
                assert!(!content.contains("<user_annotations>"));
                assert_eq!(references, vec![ref_chip.clone()]);
                assert_eq!(annotations, vec![ann.clone()]);
            }
            other => panic!("expected UserMessage, got {other:?}"),
        },
        other => panic!("expected PromptSubmitted, got {other:?}"),
    }

    // Re-selecting the thread confirms draft was cleared and stored transcript stays clean.
    handle
        .try_send(UiCommand::SelectThread {
            thread_id: thread_id.clone(),
            tail_limit: 20,
        })
        .unwrap();
    match wait_event(&handle, &mut guard).event {
        CoreEvent::ThreadSelected {
            tail_page, draft, ..
        } => {
            assert!(draft.is_none(), "submitted draft must be cleared in SQLite");
            assert_eq!(tail_page.items.len(), 1);
            assert_eq!(tail_page.items[0].item.copyable_message_text(), Some("请逐点回复"));
        }
        other => panic!("expected ThreadSelected, got {other:?}"),
    }

    // Verify unified Harness prompt packing escapes delimiters while combining refs + annotations.
    let harness_prompt =
        format_prompt_with_references_and_annotations("请逐点回复", &[ref_chip], &[ann]);
    assert!(harness_prompt.contains("[Referenced Threads (on-demand read only)]"));
    assert!(harness_prompt.contains("<annotation id=\"[#1]\">"));
    assert!(harness_prompt.contains("&lt;/quoted_excerpt&gt;"));
    assert!(harness_prompt.contains("&lt;/annotation_note&gt;"));
    assert!(harness_prompt.ends_with("\n\n请逐点回复"));

    handle.shutdown_sync();
}

#[test]
fn v3_15_mention_pinned_messages_readonly_query_and_targeted_excerpt_zero_schema_change() {
    use crate::delegation::tools::format_prompt_with_thread_references;
    use crate::model::{ToolCallRecord, ToolPayload, ToolStatus};
    use crate::theme::ToolCategory;

    let handle = CoreRuntime::spawn_in_memory(CoreRuntimeConfig::default());
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: r"D:\Projects\v3-15-mention".into(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    handle
        .try_send(UiCommand::CreateThread {
            workspace_id: ws_id.clone(),
            title: "历史会话 A".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: Some(ThinkingLevel::High),
            native_session_id: None,
        })
        .unwrap();
    let thr_a = match wait_event(&handle, &mut guard).event {
        CoreEvent::ThreadCreated { thread, .. } => thread.id,
        other => panic!("expected ThreadCreated, got {other:?}"),
    };

    // Append: seq=1 user, seq=2 finalized assistant, seq=3 tool_call (must be excluded),
    // seq=4 streaming assistant (must be excluded), seq=5 finalized assistant.
    let items = vec![
        TranscriptItem::user("u-1", "请核对 V3-05 的游标机制", "10:00"),
        TranscriptItem::assistant("a-2", "第一条定稿结论：游标固定在第 2 条。", "10:01", false),
        TranscriptItem::tool_call(ToolCallRecord {
            id: "t-3".into(),
            category: ToolCategory::Read,
            tool_name: "read_file".into(),
            summary: "crates/core/src/lib.rs".into(),
            status: ToolStatus::Succeeded,
            line_count: Some(12),
            duration_ms: Some(4),
            payload: ToolPayload::Text {
                detail: "tool output should never appear as pinned message".into(),
            },
            expanded: false,
        }),
        TranscriptItem::assistant("a-4", "仍在流式输出中…", "10:02", true),
        TranscriptItem::assistant("a-5", "第二条定稿结论：后续补充建议。", "10:03", false),
    ];
    for item in items {
        handle
            .try_send(UiCommand::AppendTranscriptItem {
                thread_id: thr_a.clone(),
                item: Box::new(item),
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::TranscriptItemAppended { .. } => {}
            other => panic!("expected TranscriptItemAppended, got {other:?}"),
        }
    }

    // Read-only query returns ONLY user & finalized assistant messages with real item_seq.
    handle
        .try_send(UiCommand::LoadMentionPinnedMessages {
            workspace_id: Some(ws_id.clone()),
            active_thread_id: Some(thr_a.clone()),
            limit: 16,
        })
        .unwrap();
    let messages = match wait_event(&handle, &mut guard).event {
        CoreEvent::MentionPinnedMessagesLoaded { messages, .. } => messages,
        other => panic!("expected MentionPinnedMessagesLoaded, got {other:?}"),
    };
    let seqs: Vec<i64> = messages.iter().map(|m| m.item_seq).collect();
    assert_eq!(seqs, vec![5, 2, 1]);
    assert!(messages.iter().all(|m| m.is_current_thread));
    assert_eq!(messages[1].role, "assistant");
    assert!(messages[1].preview.contains("第一条定稿结论"));

    // Selecting item_seq=2 pinned reference extracts THAT exact message (NOT latest seq=5)!
    let pinned_ref = messages[1].to_pinned_reference();
    assert_eq!(pinned_ref.pinned_item_seq, Some(2));
    handle
        .try_send(UiCommand::ExtractThreadReferenceExcerpt {
            target_draft_key: thr_a.clone(),
            reference: pinned_ref.clone(),
            max_bytes: 1024,
        })
        .unwrap();
    match wait_event(&handle, &mut guard).event {
        CoreEvent::ThreadReferenceExcerptReady(excerpt) => {
            assert!(excerpt.available);
            assert_eq!(excerpt.item_seq, Some(2));
            assert!(excerpt.excerpt.contains("第一条定稿结论"));
            assert!(!excerpt.excerpt.contains("第二条定稿结论"));
        }
        other => panic!("expected ThreadReferenceExcerptReady, got {other:?}"),
    }

    // Prompt reference formatting includes V3-05 `at_seq` contract alongside normal thread chip.
    let plain_ref = ThreadReference::local(&thr_a, "历史会话 A", HarnessKind::Codex);
    let formatted =
        format_prompt_with_thread_references("请基于 @msg 复核", &[plain_ref, pinned_ref]);
    assert!(formatted.contains("[pinned item_seq=#2]"));
    assert!(formatted.contains("at_seq=<seq>"));
    assert!(formatted.contains("--at-seq <seq>"));
    assert!(formatted.ends_with("\n\n请基于 @msg 复核"));

    handle.shutdown_sync();
}
