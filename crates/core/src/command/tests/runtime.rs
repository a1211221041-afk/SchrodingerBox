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
                    images: Vec::new(),
                    files: Vec::new(),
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
                    images: Vec::new(),
                    files: Vec::new(),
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
                    images: Vec::new(),
                    files: Vec::new(),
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
                    images: Vec::new(),
                    files: Vec::new(),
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
                ..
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
                ..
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
                ..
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
                images: Vec::new(),
                files: Vec::new(),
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
fn v3_14_codex_agy_pi_wire_image_protocols_and_image_only_submissions() {
    use base64::Engine as _;
    use image::{ImageFormat as RasterFormat, Rgba, RgbaImage};
    use std::io::Cursor;

    let root = std::env::temp_dir().join(format!(
        "gpui-wb-v3-14-wire-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();

    let db_path = root.join("workbench.sqlite");
    let attachments_dir = crate::model::attachments_dir_for_db_path(&db_path);
    let mut png_bytes = Vec::new();
    image::DynamicImage::ImageRgba8(RgbaImage::from_pixel(48, 32, Rgba([59, 130, 246, 255])))
        .write_to(&mut Cursor::new(&mut png_bytes), RasterFormat::Png)
        .unwrap();
    let att = crate::model::ingest_image_bytes(
        &attachments_dir,
        &png_bytes,
        Some("image/png"),
        Some("wire-shot.png"),
        1_766_100_000_000,
    )
    .expect("ingest wire test png");
    let expected_abs_path = attachments_dir.join(&att.rel_path);
    let expected_b64 = base64::engine::general_purpose::STANDARD.encode(
        std::fs::read(&expected_abs_path).unwrap(),
    );

    let codex_log = root.join("codex-turn-start.jsonl");
    let agy_log = root.join("agy-prompt.jsonl");
    let pi_log = root.join("pi-prompt.jsonl");

    let codex_script = root.join("fake-codex-img.mjs");
    std::fs::write(
        &codex_script,
        format!(
            r#"
import fs from 'node:fs';
import readline from 'node:readline';
const logPath = {log};
const rl = readline.createInterface({{ input: process.stdin, crlfDelay: Infinity }});
function send(obj) {{ process.stdout.write(JSON.stringify(obj) + '\n'); }}
rl.on('line', (line) => {{
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') {{
    send({{ id: msg.id, result: {{ userAgent: 'fake-codex', codexHome: '.', platformFamily: 'windows', platformOs: 'windows' }} }});
  }} else if (msg.method === 'model/list') {{
    send({{ id: msg.id, result: {{ data: [{{ id: 'gpt-5.3-codex', model: 'gpt-5.3-codex', displayName: 'GPT-5.3 Codex', inputModalities: ['text', 'image'], isDefault: true, hidden: false }}] }} }});
  }} else if (msg.method === 'thread/start') {{
    send({{ id: msg.id, result: {{ thread: {{ id: 'codex-img-thr-1' }} }} }});
  }} else if (msg.method === 'turn/start') {{
    fs.appendFileSync(logPath, JSON.stringify(msg.params) + '\n');
    send({{ id: msg.id, result: {{ turn: {{ id: 'turn-img-1', status: 'inProgress' }} }} }});
    send({{ method: 'turn/started', params: {{ threadId: 'codex-img-thr-1', turn: {{ id: 'turn-img-1' }} }} }});
    send({{ method: 'turn/completed', params: {{ threadId: 'codex-img-thr-1', turn: {{ id: 'turn-img-1', status: 'completed' }} }} }});
  }}
}});
"#,
            log = serde_json::to_string(&codex_log.to_string_lossy().to_string()).unwrap()
        ),
    )
    .unwrap();

    let agy_script = root.join("fake-agy-img.mjs");
    std::fs::write(
        &agy_script,
        format!(
            r#"
import fs from 'node:fs';
import readline from 'node:readline';
const logPath = {log};
const rl = readline.createInterface({{ input: process.stdin, crlfDelay: Infinity }});
function send(obj) {{ process.stdout.write(JSON.stringify(obj) + '\n'); }}
rl.on('line', (line) => {{
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') {{
    send({{ jsonrpc: '2.0', id: msg.id, result: {{ protocolVersion: 1, agentCapabilities: {{ loadSession: true, promptCapabilities: {{ image: true }} }} }} }});
  }} else if (msg.method === 'session/new') {{
    send({{ jsonrpc: '2.0', id: msg.id, result: {{ sessionId: 'agy-img-sid-1', models: {{ currentModelId: 'gemini-2.5-pro', availableModels: [{{ modelId: 'gemini-2.5-pro', name: 'Gemini 2.5 Pro', supportsImage: true }}] }}, configOptions: [{{ id: 'model', name: 'Model', category: 'model', type: 'select', currentValue: 'gemini-2.5-pro', options: [{{ value: 'gemini-2.5-pro', name: 'Gemini 2.5 Pro', supportsImage: true }}] }}] }} }});
  }} else if (msg.method === 'session/prompt') {{
    fs.appendFileSync(logPath, JSON.stringify(msg.params) + '\n');
    send({{ jsonrpc: '2.0', id: msg.id, result: {{ stopReason: 'end_turn' }} }});
  }}
}});
"#,
            log = serde_json::to_string(&agy_log.to_string_lossy().to_string()).unwrap()
        ),
    )
    .unwrap();

    let pi_script = root.join("fake-pi-img.mjs");
    std::fs::write(
        &pi_script,
        format!(
            r#"
import fs from 'node:fs';
import readline from 'node:readline';
const logPath = {log};
const rl = readline.createInterface({{ input: process.stdin, crlfDelay: Infinity }});
function send(obj) {{ process.stdout.write(JSON.stringify(obj) + '\n'); }}
rl.on('line', (line) => {{
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.type === 'get_state') {{
    send({{ id: msg.id, type: 'response', command: 'get_state', success: true, data: {{ sessionId: 'pi-img-sid-1', sessionFile: 'pi-img.jsonl', isStreaming: false, model: {{ provider: 'anthropic', id: 'claude-sonnet-4', name: 'Claude Sonnet 4', reasoning: true, input: ['text', 'image'] }} }} }});
  }} else if (msg.type === 'get_available_models') {{
    send({{ id: msg.id, type: 'response', command: 'get_available_models', success: true, data: {{ models: [{{ provider: 'anthropic', id: 'claude-sonnet-4', name: 'Claude Sonnet 4', reasoning: true, input: ['text', 'image'] }}] }} }});
  }} else if (msg.type === 'set_model' || msg.type === 'set_thinking_level') {{
    send({{ id: msg.id, type: 'response', command: msg.type, success: true, data: {{}} }});
  }} else if (msg.type === 'prompt') {{
    fs.appendFileSync(logPath, JSON.stringify(msg) + '\n');
    send({{ id: msg.id, type: 'response', command: 'prompt', success: true, data: {{}} }});
    send({{ type: 'agent_start' }});
    send({{ type: 'agent_end' }});
  }} else if (msg.id) {{
    send({{ id: msg.id, type: 'response', command: msg.type, success: true, data: {{}} }});
  }}
}});
"#,
            log = serde_json::to_string(&pi_log.to_string_lossy().to_string()).unwrap()
        ),
    )
    .unwrap();

    let codex_script_c = codex_script.clone();
    let agy_script_c = agy_script.clone();
    let pi_script_c = pi_script.clone();

    let codex_factory: CodexClientFactory = Arc::new(move || {
        CodexClient::spawn(
            &CodexLaunchConfig {
                program: PathBuf::from("node"),
                args: vec![codex_script_c.to_string_lossy().to_string()],
                cwd: None,
                env: Vec::new(),
            },
            None,
        )
    });
    let agy_factory: AgyClientFactory = Arc::new(move |_req| {
        AgyClient::spawn(&AgyLaunchConfig {
            program: PathBuf::from("node"),
            args: vec![agy_script_c.to_string_lossy().to_string()],
            cwd: None,
            env: Vec::new(),
        })
    });
    let pi_factory: PiClientFactory = Arc::new(move |_req| {
        PiClient::spawn(&PiLaunchConfig {
            program: PathBuf::from("node"),
            args: vec![pi_script_c.to_string_lossy().to_string()],
            cwd: None,
            env: Vec::new(),
        })
    });

    let handle = CoreRuntime::spawn_inner(
        DbSource::File(db_path.clone()),
        CoreRuntimeConfig::default(),
        Some(codex_factory),
        Some(pi_factory),
        Some(agy_factory),
        None,
        BiliLaunchInjector::default(),
    );
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: root.to_string_lossy().to_string(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    // 1. Codex image-only submission -> wire `localImage` with absolute path.
    handle
        .try_send(UiCommand::SubmitMediaPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "   ".into(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-5.3-codex".into()),
            thinking_level: None,
            origin: SubmitOrigin::user(None, 1),
            references: Vec::new(),
            annotations: Vec::new(),
            images: vec![att.clone()],
        })
        .unwrap();
    // Wait until codex turn completes.
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        if let Some(ev) = handle.recv_event_timeout(Duration::from_millis(200)) {
            let ev = guard.accept(ev).unwrap();
            if let CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } = ev.event
            {
                break;
            }
        }
    }
    let codex_raw = std::fs::read_to_string(&codex_log).expect("codex turn/start log");
    let codex_params: serde_json::Value =
        serde_json::from_str(codex_raw.lines().next().unwrap()).unwrap();
    let codex_input = codex_params["input"].as_array().unwrap();
    assert_eq!(codex_input.len(), 1, "image-only Codex turn omits empty text item");
    assert_eq!(codex_input[0]["type"], "localImage");
    assert_eq!(
        codex_input[0]["path"].as_str().unwrap(),
        expected_abs_path.to_string_lossy().as_ref()
    );

    // 2. agy image-only submission -> wire ACP `image` content block (base64 + mimeType).
    handle
        .try_send(UiCommand::SubmitMediaPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: String::new(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::user(None, 2),
            references: Vec::new(),
            annotations: Vec::new(),
            images: vec![att.clone()],
        })
        .unwrap();
    let mut agy_events = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        if agy_log.exists() && !std::fs::read_to_string(&agy_log).unwrap_or_default().is_empty() {
            break;
        }
        if let Some(ev) = handle.recv_event_timeout(Duration::from_millis(100)) {
            let ev = guard.accept(ev).unwrap();
            agy_events.push(format!("{:?}", ev.event));
        }
    }
    let agy_raw = std::fs::read_to_string(&agy_log)
        .unwrap_or_else(|e| panic!("agy session/prompt log ({e}); events={agy_events:?}"));
    let agy_params: serde_json::Value =
        serde_json::from_str(agy_raw.lines().next().unwrap()).unwrap();
    let agy_prompt = agy_params["prompt"].as_array().unwrap();
    assert_eq!(agy_prompt.len(), 1, "image-only agy prompt omits empty text block");
    assert_eq!(agy_prompt[0]["type"], "image");
    assert_eq!(agy_prompt[0]["mimeType"], "image/png");
    assert_eq!(agy_prompt[0]["data"], expected_b64);

    // 3. Pi image-only submission -> wire Pi RPC `images` payload.
    handle
        .try_send(UiCommand::SubmitMediaPrompt {
            workspace_id: ws_id,
            thread_id: None,
            content: String::new(),
            harness: HarnessKind::Pi,
            model_id: Some("anthropic/claude-sonnet-4".into()),
            thinking_level: None,
            origin: SubmitOrigin::user(None, 3),
            references: Vec::new(),
            annotations: Vec::new(),
            images: vec![att],
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        if pi_log.exists() && !std::fs::read_to_string(&pi_log).unwrap_or_default().is_empty() {
            break;
        }
        if let Some(ev) = handle.recv_event_timeout(Duration::from_millis(100)) {
            let _ = guard.accept(ev).unwrap();
        }
    }
    let pi_raw = std::fs::read_to_string(&pi_log).expect("pi prompt log");
    let pi_msg: serde_json::Value =
        serde_json::from_str(pi_raw.lines().next().unwrap()).unwrap();
    assert_eq!(pi_msg["type"], "prompt");
    assert_eq!(pi_msg["message"], "");
    let pi_imgs = pi_msg["images"].as_array().unwrap();
    assert_eq!(pi_imgs.len(), 1);
    assert_eq!(pi_imgs[0]["type"], "image");
    assert_eq!(pi_imgs[0]["mimeType"], "image/png");
    assert_eq!(pi_imgs[0]["data"], expected_b64);

    handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn v3_14_explicit_rejection_for_oversized_missing_non_vision_and_remote_images() {
    use image::{ImageFormat as RasterFormat, Rgba, RgbaImage};
    use std::io::Cursor;

    let root = std::env::temp_dir().join(format!(
        "gpui-wb-v3-14-reject-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();

    let db_path = root.join("workbench.sqlite");
    let attachments_dir = crate::model::attachments_dir_for_db_path(&db_path);
    let mut png_bytes = Vec::new();
    image::DynamicImage::ImageRgba8(RgbaImage::from_pixel(32, 32, Rgba([239, 68, 68, 255])))
        .write_to(&mut Cursor::new(&mut png_bytes), RasterFormat::Png)
        .unwrap();
    let valid_att = crate::model::ingest_image_bytes(
        &attachments_dir,
        &png_bytes,
        Some("image/png"),
        Some("reject-test.png"),
        1_766_200_000_000,
    )
    .unwrap();

    let codex_log = root.join("codex-must-stay-empty.jsonl");
    let agy_log = root.join("agy-must-stay-empty.jsonl");
    let pi_log = root.join("pi-must-stay-empty.jsonl");

    // Non-vision Codex model catalog (`inputModalities: ["text"]`).
    let codex_script = root.join("fake-codex-novision.mjs");
    std::fs::write(
        &codex_script,
        format!(
            r#"
import fs from 'node:fs';
import readline from 'node:readline';
const logPath = {log};
const rl = readline.createInterface({{ input: process.stdin, crlfDelay: Infinity }});
function send(obj) {{ process.stdout.write(JSON.stringify(obj) + '\n'); }}
rl.on('line', (line) => {{
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') {{
    send({{ id: msg.id, result: {{ userAgent: 'fake-codex', codexHome: '.', platformFamily: 'windows', platformOs: 'windows' }} }});
  }} else if (msg.method === 'model/list') {{
    send({{ id: msg.id, result: {{ data: [{{ id: 'codex-text-only', model: 'codex-text-only', displayName: 'Codex Text Only', inputModalities: ['text'], isDefault: true, hidden: false }}] }} }});
  }} else if (msg.method === 'thread/start') {{
    send({{ id: msg.id, result: {{ thread: {{ id: 'codex-nv-1' }} }} }});
  }} else if (msg.method === 'turn/start') {{
    fs.appendFileSync(logPath, JSON.stringify(msg.params) + '\n');
    send({{ id: msg.id, result: {{ turn: {{ id: 'turn-bad', status: 'inProgress' }} }} }});
  }}
}});
"#,
            log = serde_json::to_string(&codex_log.to_string_lossy().to_string()).unwrap()
        ),
    )
    .unwrap();

    // Non-vision agy ACP (`promptCapabilities: { image: false }`).
    let agy_script = root.join("fake-agy-novision.mjs");
    std::fs::write(
        &agy_script,
        format!(
            r#"
import fs from 'node:fs';
import readline from 'node:readline';
const logPath = {log};
const rl = readline.createInterface({{ input: process.stdin, crlfDelay: Infinity }});
function send(obj) {{ process.stdout.write(JSON.stringify(obj) + '\n'); }}
rl.on('line', (line) => {{
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') {{
    send({{ jsonrpc: '2.0', id: msg.id, result: {{ protocolVersion: 1, agentCapabilities: {{ loadSession: true, promptCapabilities: {{ image: false }} }} }} }});
  }} else if (msg.method === 'session/new') {{
    send({{ jsonrpc: '2.0', id: msg.id, result: {{ sessionId: 'agy-nv-1' }} }});
  }} else if (msg.method === 'session/prompt') {{
    fs.appendFileSync(logPath, JSON.stringify(msg.params) + '\n');
    send({{ jsonrpc: '2.0', id: msg.id, result: {{ stopReason: 'end_turn' }} }});
  }}
}});
"#,
            log = serde_json::to_string(&agy_log.to_string_lossy().to_string()).unwrap()
        ),
    )
    .unwrap();

    // Non-vision Pi model (`input: ["text"]`).
    let pi_script = root.join("fake-pi-novision.mjs");
    std::fs::write(
        &pi_script,
        format!(
            r#"
import fs from 'node:fs';
import readline from 'node:readline';
const logPath = {log};
const rl = readline.createInterface({{ input: process.stdin, crlfDelay: Infinity }});
function send(obj) {{ process.stdout.write(JSON.stringify(obj) + '\n'); }}
rl.on('line', (line) => {{
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.type === 'get_state') {{
    send({{ id: msg.id, type: 'response', command: 'get_state', success: true, data: {{ sessionId: 'pi-nv-1', sessionFile: 'pi-nv.jsonl', isStreaming: false, model: {{ provider: 'openai', id: 'text-only-pi', name: 'Text Only Pi', reasoning: false, input: ['text'] }} }} }});
  }} else if (msg.type === 'get_available_models') {{
    send({{ id: msg.id, type: 'response', command: 'get_available_models', success: true, data: {{ models: [{{ provider: 'openai', id: 'text-only-pi', name: 'Text Only Pi', reasoning: false, input: ['text'] }}] }} }});
  }} else if (msg.type === 'set_model') {{
    send({{ id: msg.id, type: 'response', command: 'set_model', success: true, data: {{}} }});
  }} else if (msg.type === 'prompt') {{
    fs.appendFileSync(logPath, JSON.stringify(msg) + '\n');
    send({{ id: msg.id, type: 'response', command: 'prompt', success: true, data: {{}} }});
  }} else if (msg.id) {{
    send({{ id: msg.id, type: 'response', command: msg.type, success: true, data: {{}} }});
  }}
}});
"#,
            log = serde_json::to_string(&pi_log.to_string_lossy().to_string()).unwrap()
        ),
    )
    .unwrap();

    let codex_s = codex_script.clone();
    let agy_s = agy_script.clone();
    let pi_s = pi_script.clone();
    let codex_factory: CodexClientFactory = Arc::new(move || {
        CodexClient::spawn(
            &CodexLaunchConfig {
                program: PathBuf::from("node"),
                args: vec![codex_s.to_string_lossy().to_string()],
                cwd: None,
                env: Vec::new(),
            },
            None,
        )
    });
    let agy_factory: AgyClientFactory = Arc::new(move |_req| {
        AgyClient::spawn(&AgyLaunchConfig {
            program: PathBuf::from("node"),
            args: vec![agy_s.to_string_lossy().to_string()],
            cwd: None,
            env: Vec::new(),
        })
    });
    let pi_factory: PiClientFactory = Arc::new(move |_req| {
        PiClient::spawn(&PiLaunchConfig {
            program: PathBuf::from("node"),
            args: vec![pi_s.to_string_lossy().to_string()],
            cwd: None,
            env: Vec::new(),
        })
    });

    let handle = CoreRuntime::spawn_inner(
        DbSource::File(db_path.clone()),
        CoreRuntimeConfig::default(),
        Some(codex_factory),
        Some(pi_factory),
        Some(agy_factory),
        None,
        BiliLaunchInjector::default(),
    );
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: root.to_string_lossy().to_string(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    let wait_for_error = |label: &str, handle: &CoreHandle, guard: &mut EventSeqGuard| -> String {
        let mut seen = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(ev) = handle.recv_event_timeout(Duration::from_millis(150)) {
                let ev = guard.accept(ev).unwrap();
                if let CoreEvent::Error { message, .. } = ev.event {
                    return message;
                }
                seen.push(format!("{:?}", ev.event));
            }
        }
        panic!("expected CoreEvent::Error for [{label}] before timeout; seen={seen:?}");
    };

    // 1. Missing local attachment file -> explicit error, zero dispatch.
    let mut missing_att = valid_att.clone();
    missing_att.rel_path = "img-missing-from-disk.png".into();
    handle
        .try_send(UiCommand::SubmitMediaPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "带缺失图片".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::user(None, 1),
            references: Vec::new(),
            annotations: Vec::new(),
            images: vec![missing_att],
        })
        .unwrap();
    let err_missing = wait_for_error("missing", &handle, &mut guard);
    assert!(err_missing.contains("缺失"), "unexpected error: {err_missing}");

    // 2. Oversized image metadata -> explicit error, zero dispatch.
    let mut huge_att = valid_att.clone();
    huge_att.byte_len = (crate::model::MAX_IMAGE_ATTACHMENT_BYTES as u64) + 1;
    handle
        .try_send(UiCommand::SubmitMediaPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "带超限图片".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::user(None, 2),
            references: Vec::new(),
            annotations: Vec::new(),
            images: vec![huge_att],
        })
        .unwrap();
    let err_oversized = wait_for_error("oversized", &handle, &mut guard);
    assert!(err_oversized.contains("超限"), "unexpected error: {err_oversized}");

    // 3. Codex non-vision model (`inputModalities: ["text"]`) -> explicit error, ZERO `turn/start`.
    handle
        .try_send(UiCommand::RefreshModels {
            harness: HarnessKind::Codex,
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(ev) = handle.recv_event_timeout(Duration::from_millis(150)) {
            let ev = guard.accept(ev).unwrap();
            if matches!(ev.event, CoreEvent::ModelsLoaded { .. }) {
                break;
            }
        }
    }
    handle
        .try_send(UiCommand::SubmitMediaPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "请看这张图".into(),
            harness: HarnessKind::Codex,
            model_id: Some("codex-text-only".into()),
            thinking_level: None,
            origin: SubmitOrigin::user(None, 3),
            references: Vec::new(),
            annotations: Vec::new(),
            images: vec![valid_att.clone()],
        })
        .unwrap();
    let err_codex_nv = wait_for_error("codex-novision", &handle, &mut guard);
    assert!(
        err_codex_nv.contains("不支持视觉"),
        "unexpected codex non-vision error: {err_codex_nv}"
    );
    assert!(
        !codex_log.exists(),
        "Codex MUST NOT silently drop images and send plain text"
    );

    // 4. Pi non-vision model (`input: ["text"]`) -> explicit error, ZERO `prompt`.
    handle
        .try_send(UiCommand::SubmitMediaPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "请看这张图".into(),
            harness: HarnessKind::Pi,
            model_id: Some("openai/text-only-pi".into()),
            thinking_level: None,
            origin: SubmitOrigin::user(None, 4),
            references: Vec::new(),
            annotations: Vec::new(),
            images: vec![valid_att.clone()],
        })
        .unwrap();
    let err_pi_nv = wait_for_error("pi-novision", &handle, &mut guard);
    assert!(
        err_pi_nv.contains("不支持视觉"),
        "unexpected pi non-vision error: {err_pi_nv}"
    );
    assert!(
        !pi_log.exists(),
        "Pi MUST NOT silently drop images and send plain text"
    );

    // 5. agy non-vision ACP (`promptCapabilities.image = false`) -> explicit error, ZERO `session/prompt`.
    handle
        .try_send(UiCommand::SubmitMediaPrompt {
            workspace_id: ws_id,
            thread_id: None,
            content: "请看这张图".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::user(None, 5),
            references: Vec::new(),
            annotations: Vec::new(),
            images: vec![valid_att.clone()],
        })
        .unwrap();
    let err_agy_nv = wait_for_error("agy-novision", &handle, &mut guard);
    assert!(
        err_agy_nv.contains("不支持图像输入"),
        "unexpected agy non-vision error: {err_agy_nv}"
    );
    assert!(
        !agy_log.exists(),
        "agy MUST NOT silently drop images and send plain text"
    );

    // 6. Cross-host remote thread image submission -> explicit error, ZERO silent drop.
    handle
        .try_send(UiCommand::SendRemoteMediaPrompt {
            host_id: "peer-host-b".into(),
            thread_id: "remote-thr-1".into(),
            shared_workspace_id: Some("shared-ws-1".into()),
            content: "远端发图测试".into(),
            references: Vec::new(),
            annotations: Vec::new(),
            images: vec![valid_att],
            draft_key: "remote::peer-host-b::remote-thr-1".into(),
            draft_version: 1,
        })
        .unwrap();
    let err_remote = wait_for_error("remote-image", &handle, &mut guard);
    assert!(
        err_remote.contains("跨电脑远端会话不支持发送图片附件"),
        "unexpected remote image error: {err_remote}"
    );

    handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&root);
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

#[test]
fn v3_16_core_runtime_fts5_search_and_select_thread_at_seq_jump() {
    let handle = CoreRuntime::spawn_in_memory(CoreRuntimeConfig::default());
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: r"D:\Projects\v3-16-fts-jump".into(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    handle
        .try_send(UiCommand::CreateThread {
            workspace_id: ws_id,
            title: "常规对话标题".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    let thread_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::ThreadCreated { thread, .. } => thread.id,
        other => panic!("expected ThreadCreated, got {other:?}"),
    };

    // Append 30 messages where item_seq = 3 contains a unique error code + Chinese keyword.
    for seq in 1..=30 {
        let item = if seq == 3 {
            TranscriptItem::assistant(
                "hit-msg-3",
                "排查结论：鉴权服务返回 ERR_AUTH_403 导致令牌失效",
                "刚刚",
                false,
            )
        } else {
            TranscriptItem::user(format!("pad-msg-{seq}"), format!("常规填充内容 {seq}"), "刚刚")
        };
        handle
            .try_send(UiCommand::AppendTranscriptItem {
                thread_id: thread_id.clone(),
                item: Box::new(item),
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::TranscriptItemAppended { .. } => {}
            other => panic!("expected TranscriptItemAppended, got {other:?}"),
        }
    }

    // Search via CoreRuntime for Chinese + error code.
    handle
        .try_send(UiCommand::SearchThreads {
            query: "鉴权 ERR_AUTH_403".into(),
            inbox_only: false,
            page: 0,
            page_size: 20,
        })
        .unwrap();
    let search_page = match wait_event(&handle, &mut guard).event {
        CoreEvent::SearchResults(page) => page,
        other => panic!("expected SearchResults, got {other:?}"),
    };
    assert_eq!(search_page.total_matches, 1);
    assert_eq!(search_page.results.len(), 1);
    let body_hit = search_page.results[0]
        .body_hit
        .clone()
        .expect("must return body hit with item_seq");
    assert_eq!(body_hit.item_seq, 3);
    assert_eq!(body_hit.item_id, "hit-msg-3");
    assert!(!body_hit.snippet_highlights.is_empty());

    // Jump to `item_seq = 3` using a small `tail_limit = 5` (which would normally miss seq=3).
    handle
        .try_send(UiCommand::SelectThreadAtSeq {
            thread_id: thread_id.clone(),
            target_seq: body_hit.item_seq,
            tail_limit: 5,
        })
        .unwrap();
    let (thread_meta, tail_page, draft) = match wait_event(&handle, &mut guard).event {
        CoreEvent::ThreadSelected {
            thread,
            tail_page,
            draft,
            ..
        } => (thread, tail_page, draft),
        other => panic!("expected ThreadSelected, got {other:?}"),
    };
    assert!(
        tail_page
            .items
            .iter()
            .any(|it| it.item_seq == 3 && it.item.id() == "hit-msg-3"),
        "SelectThreadAtSeq must load a window covering target_seq=3"
    );

    let mut store = WorkbenchStore::empty_for_persistence();
    store.apply_search_page(search_page, false);
    store.set_active_search_jump(Some(crate::model::SearchJumpTarget {
        thread_id,
        item_seq: body_hit.item_seq,
        item_id: body_hit.item_id,
        query: "鉴权 ERR_AUTH_403".into(),
        source_highlight: body_hit.source_highlight,
    }));
    store.apply_thread_tail_page(thread_meta, tail_page, draft);
    let resolved_idx = store
        .resolve_active_search_jump_index()
        .expect("store must resolve exact transcript row for item_seq=3");
    assert_eq!(
        store.active_thread().unwrap().transcript[resolved_idx].id(),
        "hit-msg-3"
    );

    handle.shutdown_sync();
}

#[test]
fn wo028_core_runtime_loads_prompt_anchors_and_loads_until_seq() {
    let handle = CoreRuntime::spawn_in_memory(CoreRuntimeConfig::default());
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: r"D:\Projects\wo028-runtime".into(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    handle
        .try_send(UiCommand::CreateThread {
            workspace_id: ws_id,
            title: "WO-028 运行时协议验证".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    let thread_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::ThreadCreated { thread, .. } => thread.id,
        other => panic!("expected ThreadCreated, got {other:?}"),
    };

    for turn in 1..=12usize {
        handle
            .try_send(UiCommand::AppendTranscriptItem {
                thread_id: thread_id.clone(),
                item: Box::new(TranscriptItem::user(
                    format!("rt-u-{turn}"),
                    format!("真实问题 #{turn}"),
                    format!("11:{turn:02}"),
                )),
            })
            .unwrap();
        let _ = wait_event(&handle, &mut guard);
        handle
            .try_send(UiCommand::AppendTranscriptItem {
                thread_id: thread_id.clone(),
                item: Box::new(TranscriptItem::assistant(
                    format!("rt-a-{turn}"),
                    format!("**回答 #{turn}**"),
                    format!("11:{turn:02}"),
                    false,
                )),
            })
            .unwrap();
        let _ = wait_event(&handle, &mut guard);
        if turn == 5 {
            handle
                .try_send(UiCommand::AppendTranscriptItem {
                    thread_id: thread_id.clone(),
                    item: Box::new(TranscriptItem::user(
                        "rt-wake-5",
                        "[workbench thread watch] done",
                        "11:05",
                    )),
                })
                .unwrap();
            let _ = wait_event(&handle, &mut guard);
        }
    }

    // Select tail 6 items (~3 turns) and request full prompt anchors.
    handle
        .try_send(UiCommand::SelectThread {
            thread_id: thread_id.clone(),
            tail_limit: 6,
        })
        .unwrap();
    let (thread, tail_page, draft) = match wait_event(&handle, &mut guard).event {
        CoreEvent::ThreadSelected {
            thread,
            tail_page,
            draft,
            ..
        } => (thread, tail_page, draft),
        other => panic!("expected ThreadSelected, got {other:?}"),
    };
    let mut store = WorkbenchStore::empty_for_persistence();
    store.apply_thread_tail_page(thread, tail_page, draft);
    let before_seq = store.active_thread().unwrap().earliest_loaded_seq.unwrap();

    handle
        .try_send(UiCommand::LoadThreadPromptAnchors {
            thread_id: thread_id.clone(),
        })
        .unwrap();
    let anchors = match wait_event(&handle, &mut guard).event {
        CoreEvent::ThreadPromptAnchorsLoaded {
            thread_id: tid,
            anchors,
        } => {
            assert_eq!(tid, thread_id);
            store.apply_thread_prompt_anchors(tid, anchors.clone());
            anchors
        }
        other => panic!("expected ThreadPromptAnchorsLoaded, got {other:?}"),
    };
    assert_eq!(anchors.len(), 12);
    assert_eq!(anchors[1].item_id, "rt-u-2");
    assert_eq!(anchors[1].reply_preview.as_deref(), Some("回答 #2"));

    // Jump to unloaded turn #2 via LoadTranscriptUntilSeq -> OlderTranscriptPageLoaded.
    let target_seq = anchors[1].item_seq;
    assert!(target_seq < before_seq);
    handle
        .try_send(UiCommand::LoadTranscriptUntilSeq {
            thread_id: thread_id.clone(),
            target_seq,
            before_seq,
        })
        .unwrap();
    match wait_event(&handle, &mut guard).event {
        CoreEvent::OlderTranscriptPageLoaded(page) => {
            assert_eq!(page.earliest_seq, Some(target_seq));
            assert!(page.has_more);
            let prepended = store.apply_older_transcript_page(page);
            assert!(prepended > 0);
        }
        other => panic!("expected OlderTranscriptPageLoaded, got {other:?}"),
    }

    let active = store.active_thread().unwrap();
    assert!(active.find_transcript_item_index("rt-u-2").is_some());
    assert_eq!(active.earliest_loaded_seq, Some(target_seq));
    assert!(active.has_older_history);

    handle.shutdown_sync();
}

#[test]
fn wo014_select_thread_reopen_after_eviction_backfills_parent_prompt_and_paginates_cleanly() {
    let handle = CoreRuntime::spawn_in_memory(CoreRuntimeConfig::default());
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: "/tmp/wo014-runtime".into(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    handle
        .try_send(UiCommand::CreateThread {
            workspace_id: ws_id.clone(),
            title: "Gpu Table Ho... 子会话".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    let child_tid = match wait_event(&handle, &mut guard).event {
        CoreEvent::ThreadCreated { thread, .. } => thread.id,
        other => panic!("expected ThreadCreated, got {other:?}"),
    };

    handle
        .try_send(UiCommand::CreateThread {
            workspace_id: ws_id,
            title: "另一个会话（用于触发驱逐）".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    let other_tid = match wait_event(&handle, &mut guard).event {
        CoreEvent::ThreadCreated { thread, .. } => thread.id,
        other => panic!("expected ThreadCreated, got {other:?}"),
    };

    // Seed seq 1..=8 (earlier turns), seq 9 (latest parent prompt), seq 10..=64 (55 tools), seq 65 (final reply).
    for i in 1..=4 {
        for item in [
            TranscriptItem::user(format!("old-u-{i}"), format!("历史消息 #{i}"), "10:00"),
            TranscriptItem::assistant(format!("old-a-{i}"), format!("历史回复 #{i}"), "10:00", false),
        ] {
            handle
                .try_send(UiCommand::AppendTranscriptItem {
                    thread_id: child_tid.clone(),
                    item: Box::new(item),
                })
                .unwrap();
            let _ = wait_event(&handle, &mut guard);
        }
    }
    handle
        .try_send(UiCommand::AppendTranscriptItem {
            thread_id: child_tid.clone(),
            item: Box::new(TranscriptItem::user(
                "parent-dispatch-9",
                "主会话委派：检查 GPU 表格渲染",
                "10:10",
            )),
        })
        .unwrap();
    let _ = wait_event(&handle, &mut guard);

    for i in 1..=55 {
        handle
            .try_send(UiCommand::AppendTranscriptItem {
                thread_id: child_tid.clone(),
                item: Box::new(TranscriptItem::tool_call(ToolCallRecord {
                    id: format!("tool-{i:02}"),
                    category: crate::theme::ToolCategory::Exec,
                    tool_name: "bash".into(),
                    summary: format!("工具调用 #{i}"),
                    status: ToolStatus::Succeeded,
                    line_count: Some(1),
                    duration_ms: Some(10),
                    payload: ToolPayload::Command {
                        command: format!("step {i}"),
                        output: String::new(),
                        exit_code: Some(0),
                        cwd: None,
                    },
                    expanded: false,
                })),
            })
            .unwrap();
        let _ = wait_event(&handle, &mut guard);
    }
    handle
        .try_send(UiCommand::AppendTranscriptItem {
            thread_id: child_tid.clone(),
            item: Box::new(TranscriptItem::assistant(
                "final-65",
                "已完成排查。",
                "10:15",
                false,
            )),
        })
        .unwrap();
    let _ = wait_event(&handle, &mut guard);

    // 1. Cold SelectThread (default 40) automatically expands back to seq 9 (57 items).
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

    handle
        .try_send(UiCommand::SelectThread {
            thread_id: child_tid.clone(),
            tail_limit: 40,
        })
        .unwrap();
    match wait_event(&handle, &mut guard).event {
        CoreEvent::ThreadSelected {
            thread,
            tail_page,
            draft,
            ..
        } => {
            assert_eq!(tail_page.items.len(), 57);
            assert_eq!(tail_page.earliest_seq, Some(9));
            assert!(tail_page.has_more);
            assert_eq!(tail_page.items.first().unwrap().item.id(), "parent-dispatch-9");
            store.apply_thread_tail_page(thread, tail_page, draft);
        }
        other => panic!("expected ThreadSelected, got {other:?}"),
    }

    // 2. Switch to another thread -> evicts child_tid's transcript from memory.
    handle
        .try_send(UiCommand::SelectThread {
            thread_id: other_tid,
            tail_limit: 40,
        })
        .unwrap();
    match wait_event(&handle, &mut guard).event {
        CoreEvent::ThreadSelected {
            thread,
            tail_page,
            draft,
            ..
        } => {
            let stats = store.apply_thread_tail_page(thread, tail_page, draft);
            assert_eq!(stats.evicted_threads, 1);
            assert_eq!(stats.evicted_items, 57);
        }
        other => panic!("expected ThreadSelected for other_tid, got {other:?}"),
    }
    let evicted_child = store.threads.iter().find(|t| t.id == child_tid).unwrap();
    assert!(!evicted_child.transcript_loaded);
    assert!(evicted_child.transcript.is_empty());

    // 3. Reopen evicted child_tid -> automatically backfills again to seq 9.
    handle
        .try_send(UiCommand::SelectThread {
            thread_id: child_tid.clone(),
            tail_limit: 40,
        })
        .unwrap();
    match wait_event(&handle, &mut guard).event {
        CoreEvent::ThreadSelected {
            thread,
            tail_page,
            draft,
            ..
        } => {
            assert_eq!(tail_page.items.len(), 57);
            assert_eq!(tail_page.earliest_seq, Some(9));
            assert!(tail_page.has_more);
            store.apply_thread_tail_page(thread, tail_page, draft);
        }
        other => panic!("expected reload ThreadSelected, got {other:?}"),
    }

    // 4. Manual LoadOlderTranscriptPage prepends seq 1..=8 cleanly with zero duplicates/gaps.
    handle
        .try_send(UiCommand::LoadOlderTranscriptPage {
            thread_id: child_tid,
            before_seq: 9,
            limit: 40,
        })
        .unwrap();
    match wait_event(&handle, &mut guard).event {
        CoreEvent::OlderTranscriptPageLoaded(page) => {
            assert_eq!(page.items.len(), 8);
            assert_eq!(page.earliest_seq, Some(1));
            assert!(!page.has_more);
            assert_eq!(store.apply_older_transcript_page(page), 8);
        }
        other => panic!("expected OlderTranscriptPageLoaded, got {other:?}"),
    }

    let active = store.active_thread().unwrap();
    assert_eq!(active.transcript.len(), 65);
    assert_eq!(active.transcript[0].id(), "old-u-1");
    assert_eq!(active.transcript[8].id(), "parent-dispatch-9");
    assert_eq!(active.transcript[64].id(), "final-65");
    assert!(!active.has_older_history);

    handle.shutdown_sync();
}

#[test]
fn wo_018_r018_hydrate_pinned_threads_restores_paged_out_local_pinned_family_and_skips_archived() {
    let now = unix_epoch_ms();
    let dir = std::env::temp_dir().join(format!(
        "gpui-wb-wo018-pinned-hydrate-{}-{now}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("workbench.db");
    let ws_dir = dir.join("ws-main");
    std::fs::create_dir_all(&ws_dir).unwrap();

    // Seed 18 active threads + 1 active child under an old pinned root + 1 archived old thread.
    let (pinned_root_id, pinned_child_id, archived_pinned_id) = {
        let mut db = WorkbenchDb::open(&db_path).unwrap();
        let proj = crate::model::WorkspaceProject::from_local_path(
            "ws-main",
            ws_dir.to_string_lossy().as_ref(),
        );
        db.upsert_project(&proj, now - 100_000).unwrap();

        let mut old_root_id = String::new();
        for idx in 0..18 {
            let ts = now - (20 - idx as i64) * 1_000;
            let thr = db
                .create_thread(
                    &proj.id,
                    &format!("历史会话 #{idx:02}"),
                    HarnessKind::Codex,
                    None,
                    None,
                    None,
                    ts,
                )
                .unwrap();
            if idx == 1 {
                old_root_id = thr.id;
            }
        }

        let child = db
            .create_thread(
                &proj.id,
                "旧置顶会话的活跃子会话",
                HarnessKind::Codex,
                None,
                None,
                None,
                now - 18_500,
            )
            .unwrap();
        db.set_thread_lineage(
            &child.id,
            Some(&old_root_id),
            Some("dlg-old-child"),
            now - 18_500,
        )
        .unwrap();
        // Attach a transcript row to verify hydration remains lightweight (loads 0 transcript rows).
        db.append_transcript_item(
            &old_root_id,
            &TranscriptItem::assistant("old-msg-1", "历史正文不应在侧栏补载时全量读入", "刚刚", false),
            now - 18_900,
        )
        .unwrap();

        let archived = db
            .create_thread(
                &proj.id,
                "已归档旧置顶会话",
                HarnessKind::Pi,
                None,
                None,
                None,
                now - 19_500,
            )
            .unwrap();
        db.archive_thread_cascade(&archived.id, now - 100).unwrap();

        (old_root_id, child.id, archived.id)
    };

    // Cold start with small page size (10) so old pinned root + child fall outside page 0!
    let handle = CoreRuntime::spawn_file(db_path, CoreRuntimeConfig::default());
    let mut guard = EventSeqGuard::new();
    let mut store = WorkbenchStore::empty_state();
    let mut pinned_set = std::collections::BTreeSet::new();
    pinned_set.insert(pinned_root_id.clone());
    pinned_set.insert(archived_pinned_id.clone());
    store.set_pinned_sidebar_thread_ids(pinned_set);

    handle
        .try_send(UiCommand::LoadInitialState {
            thread_page_size: 10,
        })
        .unwrap();
    handle
        .try_send(UiCommand::HydratePinnedThreads {
            thread_ids: vec![pinned_root_id.clone(), archived_pinned_id.clone()],
        })
        .unwrap();

    match wait_event(&handle, &mut guard).event {
        CoreEvent::InitialStateLoaded(snap) => {
            assert_eq!(snap.threads_page.threads.len(), 10);
            assert!(snap.threads_page.has_more);
            assert!(
                !snap.threads_page.threads.iter().any(|t| t.id == pinned_root_id),
                "old pinned root must start outside page 0"
            );
            store.apply_initial_snapshot(snap);
        }
        other => panic!("expected InitialStateLoaded, got {other:?}"),
    }

    match wait_event(&handle, &mut guard).event {
        CoreEvent::PinnedThreadsHydrated { threads } => {
            let ids: std::collections::BTreeSet<&str> =
                threads.iter().map(|t| t.id.as_str()).collect();
            assert!(ids.contains(pinned_root_id.as_str()));
            assert!(ids.contains(pinned_child_id.as_str()));
            assert!(
                !ids.contains(archived_pinned_id.as_str()),
                "archived pinned thread must never be resurrected"
            );
            for t in &threads {
                assert!(t.transcript.is_empty(), "hydration must not load transcript rows");
                assert!(!t.transcript_loaded);
            }
            store.apply_hydrated_pinned_threads(threads);
        }
        other => panic!("expected PinnedThreadsHydrated, got {other:?}"),
    }

    assert!(store.threads.iter().any(|t| t.id == pinned_root_id));
    assert!(store.threads.iter().any(|t| t.id == pinned_child_id));
    assert!(!store.threads.iter().any(|t| t.id == archived_pinned_id));
    let ids_after_hydrate = store.sqlite_search_result_ids.as_ref().unwrap();
    assert!(ids_after_hydrate.contains(&pinned_root_id));
    assert!(ids_after_hydrate.contains(&pinned_child_id));

    // Search with non-matching query hides pinned root from results, then clearing search restores it!
    store.filter.search_query = "zz-never-matches".into();
    handle
        .try_send(UiCommand::SearchThreads {
            query: "zz-never-matches".into(),
            inbox_only: false,
            page: 0,
            page_size: 10,
        })
        .unwrap();
    match wait_event(&handle, &mut guard).event {
        CoreEvent::SearchResults(page) => {
            store.apply_search_page(page, false);
        }
        other => panic!("expected SearchResults, got {other:?}"),
    }
    assert!(store.sqlite_search_result_ids.as_ref().unwrap().is_empty());
    assert!(
        store.threads.iter().any(|t| t.id == pinned_root_id),
        "pinned root summary stays resident in store across search"
    );

    store.filter.search_query.clear();
    handle
        .try_send(UiCommand::SearchThreads {
            query: String::new(),
            inbox_only: false,
            page: 0,
            page_size: 10,
        })
        .unwrap();
    match wait_event(&handle, &mut guard).event {
        CoreEvent::SearchResults(page) => {
            store.apply_search_page(page, false);
        }
        other => panic!("expected SearchResults on clear, got {other:?}"),
    }
    let ids_after_reset = store.sqlite_search_result_ids.as_ref().unwrap();
    assert!(ids_after_reset.contains(&pinned_root_id));
    assert!(ids_after_reset.contains(&pinned_child_id));

    // Archiving the pinned root removes both root & child from active sidebar and hydration.
    handle
        .try_send(UiCommand::ArchiveThread {
            thread_id: pinned_root_id.clone(),
        })
        .unwrap();
    match wait_event(&handle, &mut guard).event {
        CoreEvent::ThreadArchived {
            archived_thread_ids,
            archived_threads,
            ..
        } => {
            store.apply_threads_archived(&archived_thread_ids, archived_threads);
        }
        other => panic!("expected ThreadArchived, got {other:?}"),
    }
    assert!(!store.threads.iter().any(|t| t.id == pinned_root_id));
    assert!(!store.threads.iter().any(|t| t.id == pinned_child_id));
    assert!(!store.hydrated_pinned_thread_ids.contains(&pinned_root_id));

    handle
        .try_send(UiCommand::HydratePinnedThreads {
            thread_ids: vec![pinned_root_id.clone()],
        })
        .unwrap();
    match wait_event(&handle, &mut guard).event {
        CoreEvent::PinnedThreadsHydrated { threads } => {
            assert!(threads.is_empty(), "newly archived pinned root must not hydrate");
        }
        other => panic!("expected empty PinnedThreadsHydrated, got {other:?}"),
    }

    handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo_026_r031_hydrate_restores_cross_page_unpinned_and_pinned_session_tabs_and_skips_deleted_or_archived() {
    let now = unix_epoch_ms();
    let dir = std::env::temp_dir().join(format!(
        "gpui-wb-wo026-r031-tab-hydrate-{}-{now}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("workbench.db");
    let ws_dir = dir.join("ws-main");
    std::fs::create_dir_all(&ws_dir).unwrap();

    // Seed 54 active roots so DEFAULT_THREAD_SEARCH_PAGE_SIZE (50) pushes older tabs outside page 0,
    // plus an active child under the unpinned cross-page tab and an archived thread.
    let (unpinned_tab_id, unpinned_child_id, pinned_tab_id, archived_tab_id) = {
        let mut db = WorkbenchDb::open(&db_path).unwrap();
        let proj = crate::model::WorkspaceProject::from_local_path(
            "ws-main",
            ws_dir.to_string_lossy().as_ref(),
        );
        db.upsert_project(&proj, now - 200_000).unwrap();

        let mut unpinned_id = String::new();
        let mut pinned_id = String::new();
        for idx in 0..54 {
            let ts = now - (60 - idx as i64) * 1_000;
            let thr = db
                .create_thread(
                    &proj.id,
                    &format!("会话 #{idx:02}"),
                    HarnessKind::Codex,
                    None,
                    None,
                    None,
                    ts,
                )
                .unwrap();
            if idx == 1 {
                pinned_id = thr.id;
            } else if idx == 2 {
                unpinned_id = thr.id;
            }
        }

        let child = db
            .create_thread(
                &proj.id,
                "跨页非置顶标签的子会话",
                HarnessKind::Codex,
                None,
                None,
                None,
                now - 57_500,
            )
            .unwrap();
        db.set_thread_lineage(
            &child.id,
            Some(&unpinned_id),
            Some("dlg-r031-child"),
            now - 57_500,
        )
        .unwrap();

        let archived = db
            .create_thread(
                &proj.id,
                "已归档标签会话",
                HarnessKind::Pi,
                None,
                None,
                None,
                now - 59_500,
            )
            .unwrap();
        db.archive_thread_cascade(&archived.id, now - 100).unwrap();

        (unpinned_id, child.id, pinned_id, archived.id)
    };
    let deleted_tab_id = "thr-deleted-never-existed".to_string();

    let handle = CoreRuntime::spawn_file(db_path, CoreRuntimeConfig::default());
    let mut guard = EventSeqGuard::new();
    let mut store = WorkbenchStore::empty_state();
    store.set_pinned_sidebar_thread_ids(std::collections::BTreeSet::from([pinned_tab_id.clone()]));
    store.set_session_tab_local_thread_ids(std::collections::BTreeSet::from([
        unpinned_tab_id.clone(),
        pinned_tab_id.clone(),
        archived_tab_id.clone(),
        deleted_tab_id.clone(),
    ]));

    handle
        .try_send(UiCommand::LoadInitialState {
            thread_page_size: crate::model::DEFAULT_THREAD_SEARCH_PAGE_SIZE,
        })
        .unwrap();
    handle
        .try_send(UiCommand::HydratePinnedThreads {
            thread_ids: vec![
                unpinned_tab_id.clone(),
                pinned_tab_id.clone(),
                archived_tab_id.clone(),
                deleted_tab_id.clone(),
            ],
        })
        .unwrap();

    match wait_event(&handle, &mut guard).event {
        CoreEvent::InitialStateLoaded(snap) => {
            assert_eq!(snap.threads_page.threads.len(), 50);
            assert!(snap.threads_page.has_more);
            assert!(!snap.threads_page.threads.iter().any(|t| t.id == unpinned_tab_id));
            assert!(!snap.threads_page.threads.iter().any(|t| t.id == pinned_tab_id));
            store.apply_initial_snapshot(snap);
        }
        other => panic!("expected InitialStateLoaded, got {other:?}"),
    }

    match wait_event(&handle, &mut guard).event {
        CoreEvent::PinnedThreadsHydrated { threads } => {
            let hydrated_ids: std::collections::BTreeSet<&str> =
                threads.iter().map(|t| t.id.as_str()).collect();
            assert!(hydrated_ids.contains(unpinned_tab_id.as_str()));
            assert!(hydrated_ids.contains(unpinned_child_id.as_str()));
            assert!(hydrated_ids.contains(pinned_tab_id.as_str()));
            assert!(!hydrated_ids.contains(archived_tab_id.as_str()));
            assert!(!hydrated_ids.contains(deleted_tab_id.as_str()));
            store.apply_hydrated_pinned_threads(threads);
        }
        other => panic!("expected PinnedThreadsHydrated, got {other:?}"),
    }

    // Both unpinned & pinned cross-page tabs and active child are resident in store.threads,
    // while deleted & archived tabs are absent.
    assert!(store.threads.iter().any(|t| t.id == unpinned_tab_id));
    assert!(store.threads.iter().any(|t| t.id == unpinned_child_id));
    assert!(store.threads.iter().any(|t| t.id == pinned_tab_id));
    assert!(!store.threads.iter().any(|t| t.id == archived_tab_id));
    assert!(!store.threads.iter().any(|t| t.id == deleted_tab_id));

    // Unpinned session tab must NOT pollute sidebar search result IDs, whereas pinned tab stays visible.
    let search_ids = store.sqlite_search_result_ids.as_ref().unwrap();
    assert!(search_ids.contains(&pinned_tab_id));
    assert!(!search_ids.contains(&unpinned_tab_id));

    // Subsequent page-0 search refresh must NOT evict the unpinned cross-page session tab or its child.
    handle
        .try_send(UiCommand::SearchThreads {
            query: String::new(),
            inbox_only: false,
            page: 0,
            page_size: crate::model::DEFAULT_THREAD_SEARCH_PAGE_SIZE,
        })
        .unwrap();
    match wait_event(&handle, &mut guard).event {
        CoreEvent::SearchResults(page) => {
            store.apply_search_page(page, false);
        }
        other => panic!("expected SearchResults, got {other:?}"),
    }
    assert!(store.threads.iter().any(|t| t.id == unpinned_tab_id));
    assert!(store.threads.iter().any(|t| t.id == unpinned_child_id));
    assert!(store.threads.iter().any(|t| t.id == pinned_tab_id));

    handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}
