use super::super::*;
use super::wait_event;
use crate::model::{InteractionResolution, WorkbenchStore};

#[test]
fn core_runtime_lazily_starts_codex_persists_native_session_streams_and_resumes_after_restart() {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::AtomicUsize;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-codex-lazy-test-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let db_path = dir.join("workbench.db");

    let spawn_count = Arc::new(AtomicUsize::new(0));
    let start_calls = Arc::new(AtomicUsize::new(0));
    let resume_calls = Arc::new(AtomicUsize::new(0));
    let interrupt_calls = Arc::new(AtomicUsize::new(0));

    let make_factory = |spawns: Arc<AtomicUsize>,
                        starts: Arc<AtomicUsize>,
                        resumes: Arc<AtomicUsize>,
                        interrupts: Arc<AtomicUsize>|
     -> CodexClientFactory {
        Arc::new(move || {
            spawns.fetch_add(1, Ordering::SeqCst);
            let (c2s_read, c2s_write) = std::io::pipe().unwrap();
            let (s2c_read, s2c_write) = std::io::pipe().unwrap();
            let starts_c = Arc::clone(&starts);
            let resumes_c = Arc::clone(&resumes);
            let interrupts_c = Arc::clone(&interrupts);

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
                        "model/list" => send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": {
                                    "data": [{
                                        "id": "gpt-6-luna",
                                        "model": "gpt-6-luna",
                                        "displayName": "GPT-6-Luna",
                                        "description": "Live model",
                                        "defaultReasoningEffort": "high",
                                        "supportedReasoningEfforts": [],
                                        "isDefault": true,
                                        "hidden": false
                                    }],
                                    "nextCursor": null
                                }
                            }),
                        ),
                        "thread/start" => {
                            starts_c.fetch_add(1, Ordering::SeqCst);
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": {
                                        "thread": { "id": "codex-native-9001" },
                                        "model": "gpt-6-luna",
                                        "cwd": msg["params"]["cwd"]
                                    }
                                }),
                            );
                        }
                        "thread/resume" => {
                            resumes_c.fetch_add(1, Ordering::SeqCst);
                            assert_eq!(msg["params"]["threadId"], "codex-native-9001");
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": {
                                        "thread": { "id": "codex-native-9001" },
                                        "model": "gpt-6-luna",
                                        "cwd": msg["params"]["cwd"]
                                    }
                                }),
                            );
                        }
                        "turn/start" => {
                            let prompt = msg["params"]["input"][0]["text"].as_str().unwrap_or("");
                            if prompt.contains("first") {
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": id.unwrap(),
                                        "result": { "turn": { "id": "turn-a", "status": "inProgress", "items": [] } }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "turn/started",
                                        "params": { "threadId": "codex-native-9001", "turn": { "id": "turn-a", "status": "inProgress", "items": [] } }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "item/reasoning/summaryTextDelta",
                                        "params": { "threadId": "codex-native-9001", "turnId": "turn-a", "itemId": "rsn-a", "summaryIndex": 0, "delta": "分析本地工程" }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "item/started",
                                        "params": {
                                            "threadId": "codex-native-9001",
                                            "turnId": "turn-a",
                                            "startedAtMs": 10,
                                            "item": { "id": "cmd-a", "type": "commandExecution", "command": "cargo check", "status": "inProgress" }
                                        }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "item/commandExecution/outputDelta",
                                        "params": { "threadId": "codex-native-9001", "turnId": "turn-a", "itemId": "cmd-a", "delta": "Checking workbench-core\n" }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "item/completed",
                                        "params": {
                                            "threadId": "codex-native-9001",
                                            "turnId": "turn-a",
                                            "completedAtMs": 90,
                                            "item": { "id": "cmd-a", "type": "commandExecution", "command": "cargo check", "status": "completed", "aggregatedOutput": "Checking workbench-core\nFinished.", "exitCode": 0, "durationMs": 80 }
                                        }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "item/agentMessage/delta",
                                        "params": { "threadId": "codex-native-9001", "turnId": "turn-a", "itemId": "msg-a", "delta": "编译检查已通过！" }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "item/completed",
                                        "params": {
                                            "threadId": "codex-native-9001",
                                            "turnId": "turn-a",
                                            "completedAtMs": 120,
                                            "item": { "id": "msg-a", "type": "agentMessage", "text": "编译检查已通过！" }
                                        }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "thread/tokenUsage/updated",
                                        "params": {
                                            "threadId": "codex-native-9001",
                                            "turnId": "turn-a",
                                            "tokenUsage": {
                                                "total": { "totalTokens": 1200, "inputTokens": 900, "cachedInputTokens": 0, "outputTokens": 300, "reasoningOutputTokens": 50 },
                                                "last": { "totalTokens": 1200, "inputTokens": 900, "cachedInputTokens": 0, "outputTokens": 300, "reasoningOutputTokens": 50 },
                                                "modelContextWindow": 200000
                                            }
                                        }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "turn/completed",
                                        "params": { "threadId": "codex-native-9001", "turn": { "id": "turn-a", "status": "completed", "items": [], "durationMs": 1500 } }
                                    }),
                                );
                            } else {
                                // Second turn stays open so StopTurn tests turn/interrupt.
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": id.unwrap(),
                                        "result": { "turn": { "id": "turn-b", "status": "inProgress", "items": [] } }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "turn/started",
                                        "params": { "threadId": "codex-native-9001", "turn": { "id": "turn-b", "status": "inProgress", "items": [] } }
                                    }),
                                );
                            }
                        }
                        "turn/interrupt" => {
                            interrupts_c.fetch_add(1, Ordering::SeqCst);
                            assert_eq!(msg["params"]["turnId"], "turn-b");
                            send(&mut w, serde_json::json!({ "id": id.unwrap(), "result": {} }));
                        }
                        _ => {}
                    }
                }
            });

            Ok(CodexClient::from_io(s2c_read, c2s_write, None))
        })
    };

    // Session 1: verify zero Codex spawn while browsing/drafting, then lazy spawn on SubmitPrompt.
    let (ws_id, thread_id) = {
        let handle = CoreRuntime::spawn_file_with_codex_factory(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            make_factory(
                Arc::clone(&spawn_count),
                Arc::clone(&start_calls),
                Arc::clone(&resume_calls),
                Arc::clone(&interrupt_calls),
            ),
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::LoadInitialState {
                thread_page_size: 20,
            })
            .unwrap();
        assert!(matches!(
            wait_event(&handle, &mut guard).event,
            CoreEvent::InitialStateLoaded(_)
        ));

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: r"D:\Projects\codex-lazy".into(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, .. } => project.id,
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        handle
            .try_send(UiCommand::SaveDraft {
                payload: DraftPayload {
                    draft_key: String::new(),
                    text: "草稿编辑绝不拉起 Codex".into(),
                    references: Vec::new(),
                    annotations: Vec::new(),
                    images: Vec::new(),
                    files: Vec::new(),
                    version: 1,
                },
            })
            .unwrap();
        assert!(matches!(
            wait_event(&handle, &mut guard).event,
            CoreEvent::DraftSaved { .. }
        ));

        handle.try_send(UiCommand::SampleMemoryTelemetry).unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::MemoryTelemetryUpdated(t) => {
                assert_eq!(t.alive_child_processes, 0);
                assert!(t.app_private_ws_bytes > 0);
            }
            other => panic!("expected MemoryTelemetryUpdated, got {other:?}"),
        }

        // CRITICAL INVARIANT: zero Codex spawns during cold start, workspace open, drafts, and telemetry!
        assert_eq!(spawn_count.load(Ordering::SeqCst), 0);

        // First SubmitPrompt lazily spawns Codex, runs thread/start + turn/start, and streams deltas.
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "first prompt to trigger codex".into(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-6-luna".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut local_tid = String::new();
        let mut saw_native_session = false;
        let mut saw_stream_delta = false;
        let mut saw_reasoning_delta = false;
        let mut saw_tool_delta = false;
        let mut saw_token_usage = false;
        let mut saw_completed = false;

        while !saw_completed {
            let ev = wait_event(&handle, &mut guard).event;
            match ev {
                CoreEvent::PromptSubmitted { thread, .. } => {
                    local_tid = thread.id;
                }
                CoreEvent::NativeSessionUpdated {
                    native_session_id, ..
                } => {
                    assert_eq!(native_session_id.as_deref(), Some("codex-native-9001"));
                    saw_native_session = true;
                }
                CoreEvent::StreamTextDelta { delta, .. } => {
                    if delta.contains("编译检查已通过") {
                        saw_stream_delta = true;
                    }
                }
                CoreEvent::ReasoningDelta {
                    delta, is_summary, ..
                } => {
                    if is_summary && delta.contains("分析本地工程") {
                        saw_reasoning_delta = true;
                    }
                }
                CoreEvent::ToolOutputDelta { delta, .. } => {
                    if delta.contains("Checking workbench-core") {
                        saw_tool_delta = true;
                    }
                }
                CoreEvent::TurnMetricsUpdated { turn_metrics, .. } => {
                    if turn_metrics.context_used_tokens == Some(1200)
                        && turn_metrics.context_window_tokens == Some(200_000)
                    {
                        saw_token_usage = true;
                    }
                }
                CoreEvent::ThreadStateUpdated {
                    state: ThreadRunState::Completed,
                    turn_metrics,
                    ..
                } => {
                    assert_eq!(turn_metrics.elapsed_secs, Some(2));
                    saw_completed = true;
                }
                _ => {}
            }
        }

        assert_eq!(spawn_count.load(Ordering::SeqCst), 1);
        assert_eq!(start_calls.load(Ordering::SeqCst), 1);
        assert_eq!(resume_calls.load(Ordering::SeqCst), 0);
        assert!(saw_native_session);
        assert!(saw_stream_delta);
        assert!(saw_reasoning_delta);
        assert!(saw_tool_delta);
        assert!(saw_token_usage);

        // Also verify RefreshModels reuses the already-running Codex instance without re-spawning.
        handle
            .try_send(UiCommand::RefreshModels {
                harness: HarnessKind::Codex,
            })
            .unwrap();
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::ModelsLoaded { models, .. } => {
                    assert_eq!(models.len(), 1);
                    assert_eq!(models[0].id, "gpt-6-luna");
                    break;
                }
                CoreEvent::MemoryTelemetryUpdated(_) => continue,
                other => panic!("expected ModelsLoaded, got {other:?}"),
            }
        }
        assert_eq!(spawn_count.load(Ordering::SeqCst), 1);

        handle.shutdown();
        (ws_id, local_tid)
    };

    // Session 2: reopen SQLite DB in a fresh CoreRuntime, verify persisted native_session_id
    // & transcript items, then send follow-up prompt -> must call thread/resume + turn/interrupt!
    {
        let db = WorkbenchDb::open(&db_path).unwrap();
        let meta = db
            .get_thread_metadata(&thread_id, unix_epoch_ms())
            .unwrap()
            .expect("persisted thread");
        assert_eq!(
            meta.native_session_id.as_deref(),
            Some("codex-native-9001")
        );
        assert_eq!(meta.turn_metrics.context_used_tokens, Some(1200));
        let tail = db.load_transcript_tail(&thread_id, 40).unwrap();
        assert!(tail.items.len() >= 3, "user + command + assistant persisted");
        drop(db);

        let handle = CoreRuntime::spawn_file_with_codex_factory(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            make_factory(
                Arc::clone(&spawn_count),
                Arc::clone(&start_calls),
                Arc::clone(&resume_calls),
                Arc::clone(&interrupt_calls),
            ),
        );
        let mut guard = EventSeqGuard::new();

        // Selecting the thread to browse history MUST NOT spawn Codex.
        handle
            .try_send(UiCommand::SelectThread {
                thread_id: thread_id.clone(),
                tail_limit: 40,
            })
            .unwrap();
        assert!(matches!(
            wait_event(&handle, &mut guard).event,
            CoreEvent::ThreadSelected { .. }
        ));
        assert_eq!(spawn_count.load(Ordering::SeqCst), 1);

        // Sending follow-up prompt lazily spawns session 2 Codex and invokes thread/resume!
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(thread_id.clone()),
                content: "follow-up prompt to interrupt".into(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-6-luna".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        // Wait until the resumed turn enters Running state.
        loop {
            let ev = wait_event(&handle, &mut guard).event;
            if matches!(
                ev,
                CoreEvent::ThreadStateUpdated {
                    state: ThreadRunState::Running { .. },
                    ..
                }
            ) {
                break;
            }
        }
        assert_eq!(spawn_count.load(Ordering::SeqCst), 2);
        assert_eq!(start_calls.load(Ordering::SeqCst), 1);
        assert_eq!(resume_calls.load(Ordering::SeqCst), 1);

        // StopTurn forwards turn/interrupt to Codex and settles SQLite cleanly.
        handle
            .try_send(UiCommand::StopTurn {
                thread_id: thread_id.clone(),
            })
            .unwrap();
        loop {
            if matches!(
                wait_event(&handle, &mut guard).event,
                CoreEvent::TurnStopped { .. }
            ) {
                break;
            }
        }
        assert_eq!(interrupt_calls.load(Ordering::SeqCst), 1);

        handle.shutdown();
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn core_runtime_m1_05_bidirectional_requests_single_reply_auto_settle_and_r008_guards() {
    use std::io::{BufRead, BufReader, Write};

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-m1-05-test-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let db_path = dir.join("workbench.db");

    let server_replies: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let replies_clone = Arc::clone(&server_replies);

    let factory: CodexClientFactory = Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let replies_srv = Arc::clone(&replies_clone);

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
                if msg.get("method").is_none() && msg.get("id").is_some() {
                    replies_srv.lock().unwrap().push(msg.clone());
                    // Trigger next phase once previous bidirectional request is answered.
                    if msg["id"] == serde_json::json!(201) {
                        // 2. Request user input
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": 202,
                                "method": "item/tool/requestUserInput",
                                "params": {
                                    "threadId": "codex-bi-1",
                                    "turnId": "turn-1",
                                    "itemId": "q-bi-1",
                                    "isBlocking": true,
                                    "questions": [{
                                        "id": "choice",
                                        "header": "确认分支",
                                        "question": "选择目标分支",
                                        "isOther": true,
                                        "isSecret": false,
                                        "options": [
                                            { "label": "main", "description": "主分支" },
                                            { "label": "dev", "description": "开发分支" }
                                        ]
                                    }]
                                }
                            }),
                        );
                    } else if msg["id"] == serde_json::json!(202) {
                        // 3. Cancel-question + fileChange preview approval + elicitation + permissions + unsupported -32601
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": 210,
                                "method": "item/tool/requestUserInput",
                                "params": {
                                    "threadId": "codex-bi-1",
                                    "turnId": "turn-1",
                                    "itemId": "q-cancel-1",
                                    "isBlocking": true,
                                    "questions": [{
                                        "id": "optional_note",
                                        "header": "可选说明",
                                        "question": "是否附带说明",
                                        "isOther": true,
                                        "isSecret": false,
                                        "options": null
                                    }]
                                }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "item/fileChange/patchUpdated",
                                "params": {
                                    "threadId": "codex-bi-1",
                                    "turnId": "turn-1",
                                    "itemId": "fc-bi-1",
                                    "changes": [{
                                        "path": "src/pending_patch.rs",
                                        "kind": { "type": "update" },
                                        "diff": "@@ -1,1 +1,2 @@\n fn a() {}\n+fn pending() {}"
                                    }]
                                }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": 211,
                                "method": "item/fileChange/requestApproval",
                                "params": {
                                    "threadId": "codex-bi-1",
                                    "turnId": "turn-1",
                                    "itemId": "fc-bi-1",
                                    "reason": "确认修改 src/pending_patch.rs",
                                    "startedAtMs": 1995
                                }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": 203,
                                "method": "mcpServer/elicitation/request",
                                "params": {
                                    "threadId": "codex-bi-1",
                                    "serverName": "docs-mcp",
                                    "mode": "url",
                                    "message": "打开 OAuth 授权链接",
                                    "url": "https://example.local/auth",
                                    "elicitationId": "el-1"
                                }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": 204,
                                "method": "item/permissions/requestApproval",
                                "params": {
                                    "threadId": "codex-bi-1",
                                    "turnId": "turn-1",
                                    "itemId": "perm-bi-1",
                                    "cwd": r"D:\Projects\bi",
                                    "reason": "请求写权限",
                                    "startedAtMs": 2000,
                                    "permissions": { "network": { "enabled": true } }
                                }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": 205,
                                "method": "account/chatgptAuthTokens/refresh",
                                "params": { "reason": "unauthorized" }
                            }),
                        );
                    } else if msg["id"] == serde_json::json!(204) {
                        // 4. Issue a request that server resolves remotely, plus a running tool
                        // + a turnless elicitation, then fail turn-1 to test R-008!
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": 206,
                                "method": "item/commandExecution/requestApproval",
                                "params": {
                                    "threadId": "codex-bi-1",
                                    "turnId": "turn-1",
                                    "itemId": "cmd-srv-resolved",
                                    "command": "echo auto-resolved",
                                    "startedAtMs": 2010
                                }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "serverRequest/resolved",
                                "params": { "threadId": "codex-bi-1", "requestId": 206 }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "item/started",
                                "params": {
                                    "threadId": "codex-bi-1",
                                    "turnId": "turn-1",
                                    "item": {
                                        "id": "cmd-lingering",
                                        "type": "commandExecution",
                                        "command": "cargo clippy",
                                        "status": "inProgress"
                                    }
                                }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": 207,
                                "method": "mcpServer/elicitation/request",
                                "params": {
                                    "threadId": "codex-bi-1",
                                    "serverName": "keep-attention-mcp",
                                    "mode": "form",
                                    "message": "跨回合保留的待处理确认",
                                    "requestedSchema": { "type": "object", "properties": {} }
                                }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": "codex-bi-1",
                                    "turn": {
                                        "id": "turn-1",
                                        "status": "failed",
                                        "items": [],
                                        "error": { "message": "simulated failure" }
                                    }
                                }
                            }),
                        );
                    }
                    continue;
                }

                let method = msg["method"].as_str().unwrap_or("");
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": { "userAgent": "mock/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                        }),
                    ),
                    "initialized" => {}
                    "thread/start" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": { "thread": { "id": "codex-bi-1" }, "model": "gpt-6-luna" }
                        }),
                    ),
                    "turn/start" => {
                        let text = msg["params"]["input"][0]["text"].as_str().unwrap_or("");
                        if text.contains("turn-1") {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "turn": { "id": "turn-1", "status": "inProgress", "items": [] } }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/started",
                                    "params": { "threadId": "codex-bi-1", "turn": { "id": "turn-1", "status": "inProgress", "items": [] } }
                                }),
                            );
                            // 1. Command approval
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": 201,
                                    "method": "item/commandExecution/requestApproval",
                                    "params": {
                                        "threadId": "codex-bi-1",
                                        "turnId": "turn-1",
                                        "itemId": "cmd-bi-1",
                                        "command": "cargo test",
                                        "cwd": r"D:\Projects\bi",
                                        "startedAtMs": 1990
                                    }
                                }),
                            );
                        } else if text.contains("disconnect-turn") {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "turn": { "id": "turn-3", "status": "inProgress", "items": [] } }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/started",
                                    "params": { "threadId": "codex-bi-1", "turn": { "id": "turn-3", "status": "inProgress", "items": [] } }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": 209,
                                    "method": "item/fileChange/requestApproval",
                                    "params": {
                                        "threadId": "codex-bi-1",
                                        "turnId": "turn-3",
                                        "itemId": "fc-crash",
                                        "reason": "进程即将异常退出",
                                        "startedAtMs": 3000
                                    }
                                }),
                            );
                            // Brief pause so client receives 209 before abrupt EOF crash.
                            thread::sleep(Duration::from_millis(80));
                            break;
                        }
                    }
                    "turn/interrupt" => {
                        send(&mut w, serde_json::json!({ "id": id.unwrap(), "result": {} }));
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
            path: r"D:\Projects\bi".into(),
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
            content: "run turn-1 bidirectional flow".into(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-6-luna".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut local_tid = String::new();
    let mut cmd_req_id = String::new();
    let mut q_req_id = String::new();
    let mut q_cancel_req_id = String::new();
    let mut fc_req_id = String::new();
    let mut elicit_req_id = String::new();
    let mut perm_req_id = String::new();
    let mut saw_unsupported_notice = false;
    let mut saw_server_settled = false;
    let mut saw_lingering_tool_failed = false;
    let mut saw_needs_attention_preserved = false;

    // Wait for req 201 (command approval).
    while cmd_req_id.is_empty() {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => local_tid = thread.id,
            CoreEvent::InteractionRequested {
                updated_thread,
                item,
            } => {
                assert_eq!(updated_thread.state, ThreadRunState::NeedsAttention);
                assert_eq!(updated_thread.pending_interactions.len(), 1);
                cmd_req_id = item.item.interaction_id().unwrap().to_string();
            }
            _ => {}
        }
    }

    // Approve 201 twice -> strictly single reply!
    for _ in 0..2 {
        handle
            .try_send(UiCommand::ResolveApproval {
                thread_id: local_tid.clone(),
                interaction_id: cmd_req_id.clone(),
                approved: true,
                note: None,
            })
            .unwrap();
    }

    // Wait for req 202 (structured question).
    while q_req_id.is_empty() {
        if let CoreEvent::InteractionRequested { item, .. } = wait_event(&handle, &mut guard).event
        {
            q_req_id = item.item.interaction_id().unwrap().to_string();
        }
    }
    handle
        .try_send(UiCommand::ResolveQuestion {
            thread_id: local_tid.clone(),
            interaction_id: q_req_id.clone(),
            selected_options: vec!["opt-0".into()],
            free_text: Some("立即合入".into()),
        })
        .unwrap();

    // Wait for req 210 (cancelable question), req 211 (fileChange approval with attached unconfirmed preview),
    // req 203 (elicitation), req 204 (permissions), and -32601 notice.
    while q_cancel_req_id.is_empty()
        || fc_req_id.is_empty()
        || elicit_req_id.is_empty()
        || perm_req_id.is_empty()
        || !saw_unsupported_notice
    {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::InteractionRequested { item, .. } => {
                let iid = item.item.interaction_id().unwrap().to_string();
                if let TranscriptItem::Interaction { card, .. } = &item.item {
                    match &card.payload {
                        crate::model::InteractionPayload::Question(_) => {
                            q_cancel_req_id = iid;
                        }
                        crate::model::InteractionPayload::Approval(detail) => {
                            match detail.target {
                                crate::model::ApprovalTargetKind::FileChange => {
                                    assert_eq!(detail.diff_files.len(), 1);
                                    assert_eq!(detail.diff_files[0].path, "src/pending_patch.rs");
                                    assert!(
                                        !detail.diff_files[0].confirmed,
                                        "approval preview must stay unconfirmed"
                                    );
                                    fc_req_id = iid;
                                }
                                crate::model::ApprovalTargetKind::Elicitation => {
                                    elicit_req_id = iid;
                                }
                                crate::model::ApprovalTargetKind::Permissions => {
                                    perm_req_id = iid;
                                }
                                crate::model::ApprovalTargetKind::Command
                                | crate::model::ApprovalTargetKind::Confirm => {}
                            }
                        }
                    }
                }
            }
            CoreEvent::TranscriptItemAppended { item, .. } => {
                if let TranscriptItem::SystemNotice { content, .. } = item.item
                    && content.contains("-32601")
                    && content.contains("account/chatgptAuthTokens/refresh")
                {
                    saw_unsupported_notice = true;
                }
            }
            CoreEvent::TurnChangesUpdated { .. } => {
                panic!("unconfirmed patchUpdated preview must never emit TurnChangesUpdated");
            }
            _ => {}
        }
    }

    // Cancel question (210), decline fileChange (211), confirm elicitation (203), reject permissions (204).
    handle
        .try_send(UiCommand::CancelQuestion {
            thread_id: local_tid.clone(),
            interaction_id: q_cancel_req_id,
        })
        .unwrap();
    handle
        .try_send(UiCommand::ResolveApproval {
            thread_id: local_tid.clone(),
            interaction_id: fc_req_id,
            approved: false,
            note: None,
        })
        .unwrap();
    handle
        .try_send(UiCommand::ResolveApproval {
            thread_id: local_tid.clone(),
            interaction_id: elicit_req_id,
            approved: true,
            note: None,
        })
        .unwrap();
    handle
        .try_send(UiCommand::ResolveApproval {
            thread_id: local_tid.clone(),
            interaction_id: perm_req_id,
            approved: false,
            note: None,
        })
        .unwrap();

    // Wait for serverRequest/resolved (206), lingering tool failure (R-008), and
    // TurnCompleted(Failed) preserving NeedsAttention because 207 is still pending (R-008).
    while !(saw_server_settled && saw_lingering_tool_failed && saw_needs_attention_preserved) {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::InteractionResolved { resolution, .. } => {
                if matches!(resolution, InteractionResolution::Settled { ref reason } if reason.contains("服务端已结清"))
                {
                    saw_server_settled = true;
                }
            }
            CoreEvent::TranscriptItemUpserted { item, .. } => {
                if let TranscriptItem::ToolCall(rec) = item.item
                    && rec.id == "cmd-lingering"
                    && rec.status == ToolStatus::Failed
                {
                    saw_lingering_tool_failed = true;
                }
            }
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::NeedsAttention,
                ..
            } if saw_lingering_tool_failed => {
                saw_needs_attention_preserved = true;
            }
            _ => {}
        }
    }

    // Now StopTurn while 207 is pending -> auto-settles 207 with "已随回合取消结清" and zeroes inbox!
    handle
        .try_send(UiCommand::StopTurn {
            thread_id: local_tid.clone(),
        })
        .unwrap();
    let mut saw_stop_settled = false;
    let mut saw_turn_stopped = false;
    while !(saw_stop_settled && saw_turn_stopped) {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::InteractionResolved {
                updated_thread,
                resolution,
                ..
            } => {
                if matches!(resolution, InteractionResolution::Settled { ref reason } if reason.contains("已随回合取消结清"))
                {
                    assert!(updated_thread.pending_interactions.is_empty());
                    saw_stop_settled = true;
                }
            }
            CoreEvent::TurnStopped { updated_thread, .. } => {
                assert_eq!(updated_thread.state, ThreadRunState::Idle);
                assert!(updated_thread.pending_interactions.is_empty());
                saw_turn_stopped = true;
            }
            _ => {}
        }
    }

    // Finally start a turn whose Codex subprocess abruptly disconnects while 209 is pending.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(local_tid.clone()),
            content: "disconnect-turn crash test".into(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-6-luna".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut saw_disconnect_settled = false;
    let mut saw_disconnect_idle = false;
    while !(saw_disconnect_settled && saw_disconnect_idle) {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::InteractionResolved {
                updated_thread,
                resolution,
                ..
            } => {
                if matches!(resolution, InteractionResolution::Settled { ref reason } if reason.contains("已随进程断开结清"))
                {
                    assert!(updated_thread.pending_interactions.is_empty());
                    saw_disconnect_settled = true;
                }
            }
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Idle,
                ..
            } if saw_disconnect_settled => {
                saw_disconnect_idle = true;
            }
            _ => {}
        }
    }

    handle.shutdown();

    // Verify exact wire replies written back to codex app-server (strictly single-reply per ID).
    let wire = server_replies.lock().unwrap();
    let count_for = |id: i64| wire.iter().filter(|m| m["id"] == serde_json::json!(id)).count();
    assert_eq!(count_for(201), 1, "command approval must be answered strictly once");
    assert_eq!(count_for(202), 1);
    assert_eq!(count_for(210), 1);
    assert_eq!(count_for(211), 1);
    assert_eq!(count_for(203), 1);
    assert_eq!(count_for(204), 1);
    assert_eq!(count_for(205), 1);
    assert_eq!(count_for(206), 0, "server-resolved 206 must not be replied to");
    assert_eq!(count_for(207), 1, "StopTurn must send cancel reply for pending 207");

    let reply_for = |id: i64| {
        wire.iter()
            .find(|m| m["id"] == serde_json::json!(id))
            .cloned()
            .unwrap()
    };
    assert_eq!(reply_for(201)["result"]["decision"], "accept");
    assert_eq!(
        reply_for(202)["result"]["answers"]["choice"]["answers"],
        serde_json::json!(["main", "立即合入"])
    );
    assert_eq!(reply_for(210)["result"]["answers"], serde_json::json!({}));
    assert_eq!(reply_for(211)["result"]["decision"], "decline");
    assert_eq!(reply_for(203)["result"]["action"], "accept");
    assert_eq!(reply_for(204)["result"]["permissions"], serde_json::json!({}));
    assert_eq!(reply_for(205)["error"]["code"], serde_json::json!(-32601));
    assert_eq!(reply_for(207)["result"]["action"], "cancel");

    // Reopen SQLite from disk and verify zero pending interactions survive after disconnect.
    let db = WorkbenchDb::open(&db_path).unwrap();
    let meta = db
        .get_thread_metadata(&local_tid, unix_epoch_ms())
        .unwrap()
        .expect("thread persisted");
    assert!(meta.pending_interactions.is_empty());
    assert_eq!(meta.state, ThreadRunState::Idle);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn core_runtime_m1_06_projects_confirmed_file_changes_and_persists_unread_flag() {
    use std::io::{BufRead, BufReader, Write};

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-m1-06-test-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let db_path = dir.join("workbench.db");

    let factory: CodexClientFactory = Arc::new(|| {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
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
                let method = msg["method"].as_str().unwrap_or("");
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": { "userAgent": "mock/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                        }),
                    ),
                    "initialized" => {}
                    "thread/start" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": { "thread": { "id": "codex-diff-1" }, "model": "gpt-6-luna" }
                        }),
                    ),
                    "turn/start" => {
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "turn": { "id": "turn-diff-1", "status": "inProgress", "items": [] } }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/started",
                                "params": { "threadId": "codex-diff-1", "turn": { "id": "turn-diff-1", "status": "inProgress", "items": [] } }
                            }),
                        );
                        // 1. Unconfirmed patchUpdated preview -> must NOT trigger TurnChangesUpdated!
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "item/fileChange/patchUpdated",
                                "params": {
                                    "threadId": "codex-diff-1",
                                    "turnId": "turn-diff-1",
                                    "itemId": "fc-preview",
                                    "changes": [{
                                        "path": "src/preview_only.rs",
                                        "kind": { "type": "update" },
                                        "diff": "@@ -1,1 +1,2 @@\n a\n+preview"
                                    }]
                                }
                            }),
                        );
                        // 2. Failed fileChange item -> must NOT enter right-panel confirmed changes!
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "item/completed",
                                "params": {
                                    "threadId": "codex-diff-1",
                                    "turnId": "turn-diff-1",
                                    "item": {
                                        "id": "fc-preview",
                                        "type": "fileChange",
                                        "status": "declined",
                                        "changes": [{
                                            "path": "src/preview_only.rs",
                                            "kind": { "type": "update" },
                                            "diff": "@@ -1,1 +1,2 @@\n a\n+preview"
                                        }]
                                    }
                                }
                            }),
                        );
                        // 3. Confirmed completed fileChange item -> projects to TurnChangesUpdated!
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "item/completed",
                                "params": {
                                    "threadId": "codex-diff-1",
                                    "turnId": "turn-diff-1",
                                    "item": {
                                        "id": "fc-ok",
                                        "type": "fileChange",
                                        "status": "completed",
                                        "changes": [{
                                            "path": "src/alpha.rs",
                                            "kind": { "type": "update" },
                                            "diff": "@@ -1,1 +1,2 @@\n pub fn alpha() {}\n+pub fn alpha_v2() {}"
                                        }]
                                    }
                                }
                            }),
                        );
                        // 4. Authoritative multi-file turn/diff/updated snapshot!
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/diff/updated",
                                "params": {
                                    "threadId": "codex-diff-1",
                                    "turnId": "turn-diff-1",
                                    "diff": "diff --git a/src/alpha.rs b/src/alpha.rs\n--- a/src/alpha.rs\n+++ b/src/alpha.rs\n@@ -1,1 +1,2 @@\n pub fn alpha() {}\n+pub fn alpha_v2() {}\ndiff --git a/src/beta.rs b/src/beta.rs\n--- /dev/null\n+++ b/src/beta.rs\n@@ -0,0 +1,2 @@\n+pub fn beta() {}\n+pub fn beta_two() {}\n"
                                }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": "codex-diff-1",
                                    "turn": { "id": "turn-diff-1", "status": "completed", "items": [], "durationMs": 500 }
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

    let local_tid = {
        let handle = CoreRuntime::spawn_file_with_codex_factory(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            factory,
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: r"D:\Projects\diff-lab".into(),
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
                content: "apply confirmed edits".into(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-6-luna".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut tid = String::new();
        let mut change_events: Vec<Vec<UnifiedDiffFile>> = Vec::new();
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted { thread, .. } => tid = thread.id,
                CoreEvent::TurnChangesUpdated { changes, .. } => change_events.push(changes),
                CoreEvent::ThreadStateUpdated {
                    state: ThreadRunState::Completed,
                    ..
                } => break,
                _ => {}
            }
        }

        // Strictly 2 TurnChangesUpdated events (completed fc-ok + turn/diff/updated), zero previews/declined!
        assert_eq!(change_events.len(), 2);
        assert!(
            change_events
                .iter()
                .flatten()
                .all(|f| f.path != "src/preview_only.rs" && f.confirmed)
        );
        let latest = change_events.last().unwrap();
        assert_eq!(latest.len(), 2);
        assert_eq!(latest[0].path, "src/alpha.rs");
        assert_eq!((latest[0].additions, latest[0].deletions), (1, 0));
        assert_eq!(latest[1].path, "src/beta.rs");
        assert_eq!((latest[1].additions, latest[1].deletions), (2, 0));

        handle.shutdown();
        tid
    };

    // Reopen SQLite in fresh CoreRuntime: verify confirmed turn_changes & has_unread_changes persist,
    // and MarkChangesRead clears the unread flag persistently.
    {
        let handle = CoreRuntime::spawn_file(db_path.clone(), CoreRuntimeConfig::default());
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::SelectThread {
                thread_id: local_tid.clone(),
                tail_limit: 40,
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadSelected { thread, .. } => {
                assert!(thread.has_unread_changes);
                assert_eq!(thread.turn_changes.len(), 2);
                assert_eq!(thread.confirmed_diff_totals(), (2, 3, 0));
            }
            other => panic!("expected ThreadSelected, got {other:?}"),
        }

        handle
            .try_send(UiCommand::MarkChangesRead {
                thread_id: local_tid.clone(),
            })
            .unwrap();
        handle
            .try_send(UiCommand::SelectThread {
                thread_id: local_tid.clone(),
                tail_limit: 40,
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadSelected { thread, .. } => {
                assert!(!thread.has_unread_changes);
                assert_eq!(thread.turn_changes.len(), 2);
            }
            other => panic!("expected ThreadSelected after MarkChangesRead, got {other:?}"),
        }

        handle.shutdown();
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn core_runtime_m1_07_recent_project_ordering_and_live_action_summary_updates() {
    use std::io::{BufRead, BufReader, Write};

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-m1-07-test-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let db_path = dir.join("workbench.db");

    let factory: CodexClientFactory = Arc::new(|| {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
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
                let method = msg["method"].as_str().unwrap_or("");
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": { "userAgent": "mock/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                        }),
                    ),
                    "initialized" => {}
                    "thread/start" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": { "thread": { "id": "codex-m107-1" }, "model": "gpt-6-luna" }
                        }),
                    ),
                    "turn/start" => {
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "turn": { "id": "turn-m107-1", "status": "inProgress", "items": [] } }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/started",
                                "params": { "threadId": "codex-m107-1", "turn": { "id": "turn-m107-1", "status": "inProgress", "items": [] } }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "item/started",
                                "params": {
                                    "threadId": "codex-m107-1",
                                    "turnId": "turn-m107-1",
                                    "item": { "id": "rsn-1", "type": "reasoning", "summary": [], "content": [] }
                                }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "item/reasoning/summaryTextDelta",
                                "params": {
                                    "threadId": "codex-m107-1",
                                    "turnId": "turn-m107-1",
                                    "itemId": "rsn-1",
                                    "summaryIndex": 0,
                                    "delta": "分析目录结构与构建脚本"
                                }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "item/started",
                                "params": {
                                    "threadId": "codex-m107-1",
                                    "turnId": "turn-m107-1",
                                    "item": {
                                        "id": "cmd-1",
                                        "type": "commandExecution",
                                        "command": "cargo test -p workbench-core",
                                        "status": "inProgress"
                                    }
                                }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "item/fileChange/patchUpdated",
                                "params": {
                                    "threadId": "codex-m107-1",
                                    "turnId": "turn-m107-1",
                                    "itemId": "fc-1",
                                    "changes": [{
                                        "path": "crates/app/src/sidebar/mod.rs",
                                        "kind": { "type": "update" },
                                        "diff": "@@ -1,1 +1,2 @@\n a\n+b"
                                    }]
                                }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": "codex-m107-1",
                                    "turn": { "id": "turn-m107-1", "status": "completed", "items": [], "durationMs": 320 }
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

    let alpha_id;
    let beta_id;
    {
        let handle = CoreRuntime::spawn_file_with_codex_factory(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            factory,
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::OpenWorkspace {
                path: r"D:\Projects\alpha-app".into(),
            })
            .unwrap();
        alpha_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, projects } => {
                assert_eq!(projects[0].id, project.id);
                project.id
            }
            other => panic!("expected WorkspaceOpened(alpha), got {other:?}"),
        };

        // Ensure strictly advancing epoch ms between consecutive opens.
        thread::sleep(Duration::from_millis(5));
        handle
            .try_send(UiCommand::OpenWorkspace {
                path: r"D:\Projects\beta-app".into(),
            })
            .unwrap();
        beta_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, projects } => {
                assert_eq!(projects.len(), 2);
                assert_eq!(projects[0].id, project.id);
                assert_eq!(projects[1].id, alpha_id);
                project.id
            }
            other => panic!("expected WorkspaceOpened(beta), got {other:?}"),
        };

        // Re-opening/switching back to alpha promotes alpha to the top.
        thread::sleep(Duration::from_millis(5));
        handle
            .try_send(UiCommand::OpenWorkspace {
                path: r"D:\Projects\alpha-app".into(),
            })
            .unwrap();
        match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, projects } => {
                assert_eq!(project.id, alpha_id);
                assert_eq!(projects[0].id, alpha_id);
                assert_eq!(projects[1].id, beta_id);
            }
            other => panic!("expected WorkspaceOpened(alpha promoted), got {other:?}"),
        }

        // Submit prompt and collect live action_summary transitions pushed for the sidebar tree.
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: alpha_id.clone(),
                thread_id: None,
                content: "inspect sidebar summary updates".into(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-6-luna".into()),
                thinking_level: Some(ThinkingLevel::High),
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut store = WorkbenchStore::empty_for_persistence();
        let mut summaries: Vec<String> = Vec::new();
        loop {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted {
                    thread,
                    user_item,
                    created_new_thread,
                origin,
                } => {
                    store.apply_prompt_submitted(thread, user_item, created_new_thread, &origin);
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id,
                    state,
                    turn_metrics,
                } => {
                    if let ThreadRunState::Running { ref action_summary } = state {
                        summaries.push(action_summary.clone());
                    }
                    store.apply_thread_state_updated(&thread_id, state.clone(), turn_metrics);
                    if state == ThreadRunState::Completed {
                        break;
                    }
                }
                _ => {}
            }
        }

        assert!(
            summaries.iter().any(|s| s.contains("思考：分析目录结构与构建脚本")),
            "expected reasoning summary delta update, got {summaries:?}"
        );
        assert!(
            summaries.iter().any(|s| s.contains("执行命令：cargo test -p workbench-core")),
            "expected command execution summary update, got {summaries:?}"
        );
        assert!(
            summaries.iter().any(|s| s.contains("编辑 crates/app/src/sidebar/mod.rs")),
            "expected file patch summary update, got {summaries:?}"
        );

        handle.shutdown();
    }

    // Cold restart: verify recent project order persisted in SQLite (`alpha` pinned above `beta`).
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
                assert_eq!(snap.projects.len(), 2);
                assert_eq!(snap.projects[0].id, alpha_id);
                assert_eq!(snap.projects[1].id, beta_id);
            }
            other => panic!("expected InitialStateLoaded, got {other:?}"),
        }
        handle.shutdown();
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(windows)]
#[test]
fn core_runtime_m1_08_reclaim_gate_job_zero_survivors_and_mid_reclaim_prompt_buffer_resume() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};
    use std::sync::atomic::AtomicUsize;

    use crate::lifecycle::{ReclaimBlockerKind, ReclaimPhase};
    use crate::process::{ManagedProcessTree, ProcessJob};

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-m1-08-test-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let db_path = dir.join("workbench.db");

    let spawn_count = Arc::new(AtomicUsize::new(0));
    let spawn_count_factory = Arc::clone(&spawn_count);
    let first_job_slot: Arc<Mutex<Option<Arc<ProcessJob>>>> = Arc::new(Mutex::new(None));
    let first_job_factory = Arc::clone(&first_job_slot);

    // Gates allowing the test to hold the mock server at exact protocol checkpoints.
    let (release_turn1_tx, release_turn1_rx) = flume::bounded::<()>(1);
    let (release_eof_tx, release_eof_rx) = flume::bounded::<()>(1);
    let (eof_reached_tx, eof_reached_rx) = flume::bounded::<()>(1);
    let resumed_calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let resumed_calls_factory = Arc::clone(&resumed_calls);
    let turn_inputs_after_resume: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let turn_inputs_factory = Arc::clone(&turn_inputs_after_resume);

    let factory: CodexClientFactory = Arc::new(move || {
        let instance = spawn_count_factory.fetch_add(1, Ordering::SeqCst) + 1;
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();

        if instance == 1 {
            // Attach a real multi-process Windows Job Object (cmd.exe + grandchild ping.exe)
            // to prove ReclaimIdleProcess drains real OS Job PIDs to zero.
            let mut cmd = Command::new("cmd.exe");
            cmd.args(["/C", "ping -n 30 127.0.0.1 >nul"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let tree = ManagedProcessTree::spawn(&mut cmd)
                .expect("spawn real multi-process Windows Job Object");
            let job = tree.job();
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if job.alive_pids().map(|p| p.len()).unwrap_or(0) >= 2 {
                    break;
                }
                thread::sleep(Duration::from_millis(30));
            }
            *first_job_factory.lock().unwrap() = Some(job);

            let rel_turn1 = release_turn1_rx.clone();
            let rel_eof = release_eof_rx.clone();
            let eof_tx = eof_reached_tx.clone();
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
                        // Hold stdout open while CoreWorker is in `Reclaiming` so the test
                        // can submit a new prompt strictly during the reclaim window.
                        let _ = eof_tx.send(());
                        let _ = rel_eof.recv_timeout(Duration::from_secs(5));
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
                                "result": { "userAgent": "mock/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                            }),
                        ),
                        "initialized" => {}
                        "thread/start" => send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "thread": { "id": "codex-m108-thr-1" }, "model": "gpt-6-luna" }
                            }),
                        ),
                        "turn/start" => {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "turn": { "id": "turn-m108-1", "status": "inProgress", "items": [] } }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/started",
                                    "params": { "threadId": "codex-m108-thr-1", "turn": { "id": "turn-m108-1", "status": "inProgress", "items": [] } }
                                }),
                            );
                            // Trigger compaction, background subagent, and pending approval simultaneously!
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "item/started",
                                    "params": {
                                        "threadId": "codex-m108-thr-1",
                                        "turnId": "turn-m108-1",
                                        "item": { "id": "cmp-1", "type": "contextCompaction" }
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "item/started",
                                    "params": {
                                        "threadId": "codex-m108-thr-1",
                                        "turnId": "turn-m108-1",
                                        "item": { "id": "sub-1", "type": "collabAgentToolCall", "tool": "spawnAgent", "status": "inProgress" }
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": 901,
                                    "method": "item/commandExecution/requestApproval",
                                    "params": {
                                        "threadId": "codex-m108-thr-1",
                                        "turnId": "turn-m108-1",
                                        "itemId": "cmd-901",
                                        "command": "git status"
                                    }
                                }),
                            );
                        }
                        "turn/interrupt" => {
                            send(&mut w, serde_json::json!({ "id": id.unwrap(), "result": {} }));
                            // Hold TurnCompleted(interrupted) until the test verifies InterruptSettling blocks reclaim.
                            let _ = rel_turn1.recv_timeout(Duration::from_secs(5));
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/completed",
                                    "params": {
                                        "threadId": "codex-m108-thr-1",
                                        "turn": { "id": "turn-m108-1", "status": "interrupted", "items": [], "durationMs": 120 }
                                    }
                                }),
                            );
                        }
                        _ => {}
                    }
                }
            });

            Ok(CodexClient::from_io_with_process(tree, s2c_read, c2s_write, None))
        } else {
            // Second fresh Codex process spawned automatically after reclaim drains to zero.
            let resumed_log = Arc::clone(&resumed_calls_factory);
            let inputs_log = Arc::clone(&turn_inputs_factory);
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
                    let method = msg["method"].as_str().unwrap_or("");
                    let id = msg.get("id").cloned();
                    match method {
                        "initialize" => send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "userAgent": "mock/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                            }),
                        ),
                        "initialized" => {}
                        "thread/resume" => {
                            let tid = msg["params"]["threadId"].as_str().unwrap().to_string();
                            resumed_log.lock().unwrap().push(tid.clone());
                            // Small measurable resume delay so latency telemetry exercises real clock.
                            thread::sleep(Duration::from_millis(12));
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "thread": { "id": tid }, "model": "gpt-6-luna" }
                                }),
                            );
                        }
                        "turn/start" => {
                            let text = msg["params"]["input"][0]["text"]
                                .as_str()
                                .unwrap()
                                .to_string();
                            inputs_log.lock().unwrap().push(text);
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "turn": { "id": "turn-m108-2", "status": "inProgress", "items": [] } }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/started",
                                    "params": { "threadId": "codex-m108-thr-1", "turn": { "id": "turn-m108-2", "status": "inProgress", "items": [] } }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "item/completed",
                                    "params": {
                                        "threadId": "codex-m108-thr-1",
                                        "turnId": "turn-m108-2",
                                        "item": {
                                            "id": "msg-resumed-1",
                                            "type": "agentMessage",
                                            "text": "已从原会话恢复并处理暂存消息！"
                                        }
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/completed",
                                    "params": {
                                        "threadId": "codex-m108-thr-1",
                                        "turn": { "id": "turn-m108-2", "status": "completed", "items": [], "durationMs": 45 }
                                    }
                                }),
                            );
                        }
                        _ => {}
                    }
                }
            });
            Ok(CodexClient::from_io(s2c_read, c2s_write, None))
        }
    });

    let handle = CoreRuntime::spawn_file_with_codex_factory(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        factory,
    );
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: r"D:\Projects\reclaim-lab".into(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    // 1. Start turn -> enters active turn + compaction + background subagent + pending approval.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "run active turn with compaction and approval".into(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-6-luna".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut local_tid = String::new();
    let mut saw_approval = false;
    while !saw_approval {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => local_tid = thread.id,
            CoreEvent::InteractionRequested { .. } => saw_approval = true,
            _ => {}
        }
    }
    assert_eq!(spawn_count.load(Ordering::SeqCst), 1);

    // 2. Attempt manual reclaim while busy -> MUST be blocked with active turn, compaction,
    //    pending interactions, pending server requests, and active background task!
    handle
        .try_send(UiCommand::ReclaimIdleProcess {
            harness: HarnessKind::Codex,
        })
        .unwrap();
    loop {
        if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
        {
            assert_eq!(report.phase, ReclaimPhase::Blocked);
            assert!(report.process_running);
            assert!(report.alive_child_processes >= 2);
            let kinds: Vec<ReclaimBlockerKind> =
                report.blockers.iter().map(|b| b.kind).collect();
            assert!(kinds.contains(&ReclaimBlockerKind::ActiveTurn), "{kinds:?}");
            assert!(
                kinds.contains(&ReclaimBlockerKind::CompactionInProgress),
                "{kinds:?}"
            );
            assert!(
                kinds.contains(&ReclaimBlockerKind::PendingInteractions),
                "{kinds:?}"
            );
            assert!(
                kinds.contains(&ReclaimBlockerKind::PendingServerRequests),
                "{kinds:?}"
            );
            assert!(
                kinds.contains(&ReclaimBlockerKind::ActiveBackgroundTasks),
                "{kinds:?}"
            );
            break;
        }
    }

    // 3. StopTurn sends turn/interrupt (server holds turn/completed) -> InterruptSettling MUST block reclaim!
    handle
        .try_send(UiCommand::StopTurn {
            thread_id: local_tid.clone(),
        })
        .unwrap();
    loop {
        if matches!(
            wait_event(&handle, &mut guard).event,
            CoreEvent::TurnStopped { .. }
        ) {
            break;
        }
    }

    handle
        .try_send(UiCommand::ReclaimIdleProcess {
            harness: HarnessKind::Codex,
        })
        .unwrap();
    loop {
        if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
        {
            assert_eq!(report.phase, ReclaimPhase::Blocked);
            assert!(
                report
                    .blockers
                    .iter()
                    .any(|b| b.kind == ReclaimBlockerKind::InterruptSettling),
                "expected InterruptSettling blocker, got {:?}",
                report.blockers
            );
            break;
        }
    }

    // 4. Release turn/completed(interrupted) so all 5 gates pass cleanly.
    release_turn1_tx.send(()).unwrap();
    loop {
        if let CoreEvent::ThreadStateUpdated {
            state: ThreadRunState::Idle,
            ..
        } = wait_event(&handle, &mut guard).event
        {
            break;
        }
    }

    let first_job = first_job_slot
        .lock()
        .unwrap()
        .clone()
        .expect("first Job Object captured");
    assert!(
        first_job.alive_pids().unwrap().len() >= 2,
        "Job Object must still have >= 2 live processes before valid reclaim"
    );

    // 5. Trigger valid manual idle reclaim -> enters Reclaiming!
    handle
        .try_send(UiCommand::ReclaimIdleProcess {
            harness: HarnessKind::Codex,
        })
        .unwrap();
    loop {
        if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
        {
            assert_eq!(report.phase, ReclaimPhase::Reclaiming);
            break;
        }
    }
    // Wait until the teardown thread actually closed stdin on mock server #1 (mid-reclaim!).
    eof_reached_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("old mock server must observe stdin EOF during reclaim");

    // 6. Mid-reclaim prompt arrival! Must be buffered without error and without spawning a 2nd process yet.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(local_tid.clone()),
            content: "mid-reclaim keepalive prompt".into(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-6-luna".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut saw_buffered_report = false;
    while !saw_buffered_report {
        if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
            && report.phase == ReclaimPhase::Reclaiming
            && report.queued_prompts == 1
        {
            saw_buffered_report = true;
        }
    }
    assert_eq!(
        spawn_count.load(Ordering::SeqCst),
        1,
        "must never spawn a second Codex process while old process is still reclaiming"
    );

    // 7. Release old mock server stdout -> Job Object terminates to 0 PIDs -> new process
    //    spawns, calls thread/resume with original native_session_id, records resume_latency_ms,
    //    and dispatches the buffered prompt's turn/start!
    release_eof_tx.send(()).unwrap();

    let mut saw_zero_memory_telemetry = false;
    let mut saw_reclaimed_phase = false;
    let mut recorded_resume_latency: Option<u64> = None;
    let mut saw_resumed_turn_completed = false;

    while !saw_resumed_turn_completed {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::MemoryTelemetryUpdated(tel) => {
                if tel.alive_child_processes == 0 && tel.codex_private_ws_bytes == 0 {
                    saw_zero_memory_telemetry = true;
                }
            }
            CoreEvent::ProcessReclaimUpdated(report) => {
                if report.phase == ReclaimPhase::Reclaimed {
                    assert_eq!(report.alive_child_processes, 0);
                    saw_reclaimed_phase = true;
                }
                if let Some(ms) = report.last_resume_latency_ms {
                    recorded_resume_latency = Some(ms);
                    assert_eq!(
                        report.last_resumed_session_id.as_deref(),
                        Some("codex-m108-thr-1")
                    );
                }
            }
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } => {
                saw_resumed_turn_completed = true;
            }
            CoreEvent::Error { operation, message } => {
                panic!("unexpected core error during reclaim/resume ({operation}): {message}");
            }
            _ => {}
        }
    }

    assert!(
        first_job.alive_pids().unwrap().is_empty(),
        "old Job Object must have zero surviving child processes after reclaim"
    );
    assert!(saw_zero_memory_telemetry, "expected post-reclaim 0-child telemetry");
    assert!(saw_reclaimed_phase, "expected Reclaimed report");
    assert!(
        recorded_resume_latency.is_some(),
        "expected resume_latency_ms to be recorded after cold thread/resume"
    );
    assert_eq!(spawn_count.load(Ordering::SeqCst), 2);
    assert_eq!(
        resumed_calls.lock().unwrap().as_slice(),
        &["codex-m108-thr-1".to_string()]
    );
    assert_eq!(
        turn_inputs_after_resume.lock().unwrap().as_slice(),
        &["mid-reclaim keepalive prompt".to_string()]
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn core_runtime_r009_duplicate_and_empty_turn_diff_updated_does_not_rearm_unread_flag() {
    use std::io::{BufRead, BufReader, Write};

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-r009-diff-test-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let db_path = dir.join("workbench.db");
    let (send_dup_tx, send_dup_rx) = flume::bounded::<()>(1);
    let (send_clear_tx, send_clear_rx) = flume::bounded::<()>(1);

    let sample_diff = "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,1 +1,2 @@\n pub fn a() {}\n+pub fn b() {}\n";

    let factory: CodexClientFactory = Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let dup_rx = send_dup_rx.clone();
        let clear_rx = send_clear_rx.clone();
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
                let method = msg["method"].as_str().unwrap_or("");
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": { "userAgent": "mock/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                        }),
                    ),
                    "initialized" => {}
                    "thread/start" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": { "thread": { "id": "codex-r009-1" }, "model": "gpt-6-luna" }
                        }),
                    ),
                    "turn/start" => {
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "turn": { "id": "turn-r009-1", "status": "inProgress", "items": [] } }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/started",
                                "params": { "threadId": "codex-r009-1", "turn": { "id": "turn-r009-1", "status": "inProgress", "items": [] } }
                            }),
                        );
                        // 1. First confirmed diff
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/diff/updated",
                                "params": {
                                    "threadId": "codex-r009-1",
                                    "turnId": "turn-r009-1",
                                    "diff": sample_diff
                                }
                            }),
                        );
                        // 2. After test calls MarkChangesRead, emit IDENTICAL diff again!
                        let _ = dup_rx.recv_timeout(Duration::from_secs(5));
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/diff/updated",
                                "params": {
                                    "threadId": "codex-r009-1",
                                    "turnId": "turn-r009-1",
                                    "diff": sample_diff
                                }
                            }),
                        );
                        // Send a reasoning marker so the test knows the duplicate diff was processed.
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "item/started",
                                "params": {
                                    "threadId": "codex-r009-1",
                                    "turnId": "turn-r009-1",
                                    "item": { "id": "marker-1", "type": "webSearch", "query": "dup-processed" }
                                }
                            }),
                        );
                        // 3. Emit explicit empty diff to clear confirmed changes.
                        let _ = clear_rx.recv_timeout(Duration::from_secs(5));
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/diff/updated",
                                "params": {
                                    "threadId": "codex-r009-1",
                                    "turnId": "turn-r009-1",
                                    "diff": ""
                                }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": "codex-r009-1",
                                    "turn": { "id": "turn-r009-1", "status": "completed", "items": [], "durationMs": 50 }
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

    let handle = CoreRuntime::spawn_file_with_codex_factory(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        factory,
    );
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: r"D:\Projects\r009-diff".into(),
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
            content: "test duplicate diff unread guard".into(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-6-luna".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut local_tid = String::new();
    loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => local_tid = thread.id,
            CoreEvent::TurnChangesUpdated { changes, .. } => {
                assert_eq!(changes.len(), 1);
                break;
            }
            _ => {}
        }
    }

    // Mark changes read in SQLite, then trigger identical duplicate turn/diff/updated.
    handle
        .try_send(UiCommand::MarkChangesRead {
            thread_id: local_tid.clone(),
        })
        .unwrap();
    // Ensure MarkChangesRead is processed before triggering duplicate diff.
    handle
        .try_send(UiCommand::SelectThread {
            thread_id: local_tid.clone(),
            tail_limit: 20,
        })
        .unwrap();
    loop {
        if let CoreEvent::ThreadSelected { thread, .. } = wait_event(&handle, &mut guard).event
        {
            assert!(!thread.has_unread_changes);
            break;
        }
    }

    send_dup_tx.send(()).unwrap();
    loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::TurnChangesUpdated { .. } => {
                panic!("duplicate identical turn/diff/updated must not emit TurnChangesUpdated");
            }
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Running { action_summary },
                ..
            } if action_summary.contains("dup-processed") => break,
            _ => {}
        }
    }

    // Verify SQLite has_unread_changes stayed false after duplicate identical diff!
    handle
        .try_send(UiCommand::SelectThread {
            thread_id: local_tid.clone(),
            tail_limit: 20,
        })
        .unwrap();
    loop {
        if let CoreEvent::ThreadSelected { thread, .. } = wait_event(&handle, &mut guard).event
        {
            assert!(
                !thread.has_unread_changes,
                "duplicate turn/diff/updated must not re-set SQLite has_unread_changes"
            );
            assert_eq!(thread.turn_changes.len(), 1);
            break;
        }
    }

    // Now trigger explicit empty diff -> clears SQLite turn_changes & has_unread_changes!
    send_clear_tx.send(()).unwrap();
    let mut saw_empty_clear = false;
    loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::TurnChangesUpdated { changes, .. } => {
                assert!(changes.is_empty());
                saw_empty_clear = true;
            }
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } => break,
            _ => {}
        }
    }
    assert!(saw_empty_clear);

    handle.shutdown();

    let db = WorkbenchDb::open(&db_path).unwrap();
    let meta = db
        .get_thread_metadata(&local_tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert!(!meta.has_unread_changes);
    assert!(db.load_thread_turn_changes(&local_tid).unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn core_runtime_m109_disconnect_thread_read_skips_resend_when_native_accepted() {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::AtomicUsize;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-m109-accepted-test-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let db_path = dir.join("workbench.db");

    let spawn_count = Arc::new(AtomicUsize::new(0));
    let turn_starts_on_second = Arc::new(AtomicUsize::new(0));
    let thread_read_calls = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));

    let spawn_count_f = Arc::clone(&spawn_count);
    let turn_starts_2_f = Arc::clone(&turn_starts_on_second);
    let thread_read_f = Arc::clone(&thread_read_calls);

    let factory: CodexClientFactory = Arc::new(move || {
        let nth = spawn_count_f.fetch_add(1, Ordering::SeqCst) + 1;
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let turn_starts_2 = Arc::clone(&turn_starts_2_f);
        let read_log = Arc::clone(&thread_read_f);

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
                let method = msg["method"].as_str().unwrap_or("");
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": { "userAgent": "mock/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                        }),
                    ),
                    "initialized" => {}
                    "thread/start" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": { "thread": { "id": "codex-m109-thr-acc" }, "model": "gpt-6-luna" }
                        }),
                    ),
                    "turn/start" => {
                        if nth == 1 {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "turn": { "id": "turn-acc-1", "status": "inProgress", "items": [] } }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/started",
                                    "params": { "threadId": "codex-m109-thr-acc", "turn": { "id": "turn-acc-1", "status": "inProgress", "items": [] } }
                                }),
                            );
                            // Simulate abrupt process crash / stdout EOF mid-turn (no turn/completed!).
                            break;
                        } else {
                            turn_starts_2.fetch_add(1, Ordering::SeqCst);
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "turn": { "id": "turn-dup-forbidden", "status": "inProgress", "items": [] } }
                                }),
                            );
                        }
                    }
                    "thread/read" => {
                        let tid = msg["params"]["threadId"].as_str().unwrap().to_string();
                        let inc = msg["params"]["includeTurns"].as_bool().unwrap_or(false);
                        read_log.lock().unwrap().push((tid.clone(), inc));
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": {
                                    "thread": {
                                        "id": tid,
                                        "turns": [
                                            {
                                                "id": "turn-acc-1",
                                                "status": "completed",
                                                "durationMs": 320,
                                                "items": [
                                                    {
                                                        "id": "u-acc-1",
                                                        "type": "userMessage",
                                                        "content": [{ "type": "text", "text": "验证断连后原生已受理防重发" }]
                                                    },
                                                    {
                                                        "id": "a-acc-1",
                                                        "type": "agentMessage",
                                                        "text": "原生会话已实际完成本次回答，同步补齐缺失内容。"
                                                    }
                                                ]
                                            }
                                        ]
                                    }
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

    let handle = CoreRuntime::spawn_file_with_codex_factory(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        factory,
    );
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: r"D:\Projects\m109-accepted".into(),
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
            content: "验证断连后原生已受理防重发".into(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-6-luna".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut local_tid = String::new();
    loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => local_tid = thread.id,
            CoreEvent::DisconnectCheckPending {
                thread_id,
                native_session_id,
                prompt_text,
                expected_turn_id,
                ..
            } => {
                assert_eq!(thread_id, local_tid);
                assert_eq!(native_session_id, "codex-m109-thr-acc");
                assert_eq!(prompt_text, "验证断连后原生已受理防重发");
                assert_eq!(expected_turn_id.as_deref(), Some("turn-acc-1"));
                break;
            }
            _ => {}
        }
    }

    // Crucial invariant: zero silent auto-resend / zero automatic second spawn!
    assert_eq!(spawn_count.load(Ordering::SeqCst), 1);

    // User triggers "核对并恢复" -> calls `thread/read(includeTurns: true)`.
    handle
        .try_send(UiCommand::CheckDisconnectRecovery {
            thread_id: local_tid.clone(),
        })
        .unwrap();

    let mut synced_agent_text = None;
    let mut saw_skip_notice = false;
    let mut saw_resolved = false;
    while !saw_resolved {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::DisconnectRetryPrompt { .. } => {
                panic!("must NOT prompt retry when native thread/read already accepted turn");
            }
            CoreEvent::TranscriptItemUpserted { item, .. } => {
                if item.item.id() == "a-acc-1" {
                    synced_agent_text = item.item.copyable_message_text().map(str::to_string);
                }
            }
            CoreEvent::TranscriptItemAppended { item, .. } => {
                if let TranscriptItem::SystemNotice { content, .. } = item.item
                    && content.contains("原生记录已受理本次回合，已跳过重复发送")
                {
                    saw_skip_notice = true;
                }
            }
            CoreEvent::DisconnectRecoveryResolved {
                thread_id,
                accepted_by_native,
                ..
            } => {
                assert_eq!(thread_id, local_tid);
                assert!(accepted_by_native);
                saw_resolved = true;
            }
            _ => {}
        }
    }

    assert_eq!(spawn_count.load(Ordering::SeqCst), 2);
    assert_eq!(
        turn_starts_on_second.load(Ordering::SeqCst),
        0,
        "must NEVER resend turn/start when native thread/read already contains the turn"
    );
    assert_eq!(
        thread_read_calls.lock().unwrap().as_slice(),
        &[("codex-m109-thr-acc".to_string(), true)]
    );
    assert_eq!(
        synced_agent_text.as_deref(),
        Some("原生会话已实际完成本次回答，同步补齐缺失内容。")
    );
    assert!(saw_skip_notice);

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn core_runtime_m109_disconnect_not_found_prompts_retry_confirm_and_dismiss() {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::AtomicUsize;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-m109-retry-test-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let db_path = dir.join("workbench.db");

    let spawn_count = Arc::new(AtomicUsize::new(0));
    let retry_turn_inputs = Arc::new(Mutex::new(Vec::<String>::new()));

    let spawn_count_f = Arc::clone(&spawn_count);
    let retry_inputs_f = Arc::clone(&retry_turn_inputs);

    let factory: CodexClientFactory = Arc::new(move || {
        let nth = spawn_count_f.fetch_add(1, Ordering::SeqCst) + 1;
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let retry_inputs = Arc::clone(&retry_inputs_f);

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
                let method = msg["method"].as_str().unwrap_or("");
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": { "userAgent": "mock/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                        }),
                    ),
                    "initialized" => {}
                    "thread/start" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": { "thread": { "id": "codex-m109-thr-retry" }, "model": "gpt-6-luna" }
                        }),
                    ),
                    "thread/resume" => {
                        let tid = msg["params"]["threadId"].as_str().unwrap().to_string();
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "thread": { "id": tid }, "model": "gpt-6-luna" }
                            }),
                        );
                    }
                    "thread/read" => {
                        let tid = msg["params"]["threadId"].as_str().unwrap().to_string();
                        let turns = if nth == 2 {
                            serde_json::json!([])
                        } else {
                            // Only turn-retry-1 completed earlier; turn-dismiss-2 was NOT persisted!
                            serde_json::json!([
                                {
                                    "id": "turn-retry-1",
                                    "status": "completed",
                                    "items": [
                                        {
                                            "id": "u-r1",
                                            "type": "userMessage",
                                            "content": [{ "type": "text", "text": "第一轮断连待重试消息" }]
                                        }
                                    ]
                                }
                            ])
                        };
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "thread": { "id": tid, "turns": turns } }
                            }),
                        );
                    }
                    "turn/start" => {
                        let text = msg["params"]["input"][0]["text"]
                            .as_str()
                            .unwrap()
                            .to_string();
                        if nth == 1 {
                            // Crash right as turn/start arrives (never replies to turn/start!).
                            break;
                        } else if nth == 2 {
                            retry_inputs.lock().unwrap().push(text.clone());
                            if text == "第一轮断连待重试消息" {
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": id.unwrap(),
                                        "result": { "turn": { "id": "turn-retry-1", "status": "inProgress", "items": [] } }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "turn/started",
                                        "params": { "threadId": "codex-m109-thr-retry", "turn": { "id": "turn-retry-1", "status": "inProgress", "items": [] } }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "item/completed",
                                        "params": {
                                            "threadId": "codex-m109-thr-retry",
                                            "turnId": "turn-retry-1",
                                            "item": { "id": "a-retry-1", "type": "agentMessage", "text": "显式确认重试成功！" }
                                        }
                                    }),
                                );
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "method": "turn/completed",
                                        "params": {
                                            "threadId": "codex-m109-thr-retry",
                                            "turn": { "id": "turn-retry-1", "status": "completed", "items": [], "durationMs": 55 }
                                        }
                                    }),
                                );
                            } else {
                                // Second prompt disconnects mid-turn for Dismiss branch verification.
                                send(
                                    &mut w,
                                    serde_json::json!({
                                        "id": id.unwrap(),
                                        "result": { "turn": { "id": "turn-dismiss-2", "status": "inProgress", "items": [] } }
                                    }),
                                );
                                break;
                            }
                        } else {
                            retry_inputs.lock().unwrap().push(text);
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
            path: r"D:\Projects\m109-retry".into(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    // 1. Prompt disconnects while `turn/start` is in flight -> DisconnectCheckPending (expected_turn_id = None).
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "第一轮断连待重试消息".into(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-6-luna".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut local_tid = String::new();
    loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => local_tid = thread.id,
            CoreEvent::DisconnectCheckPending {
                expected_turn_id, ..
            } => {
                assert_eq!(expected_turn_id, None);
                break;
            }
            _ => {}
        }
    }
    assert_eq!(spawn_count.load(Ordering::SeqCst), 1);

    // 2. CheckDisconnectRecovery -> thread/read finds empty turns -> emits DisconnectRetryPrompt (NO resend yet!).
    handle
        .try_send(UiCommand::CheckDisconnectRecovery {
            thread_id: local_tid.clone(),
        })
        .unwrap();
    loop {
        if let CoreEvent::DisconnectRetryPrompt {
            thread_id,
            prompt_text,
            reason,
        } = wait_event(&handle, &mut guard).event
        {
            assert_eq!(thread_id, local_tid);
            assert_eq!(prompt_text, "第一轮断连待重试消息");
            assert!(!reason.is_empty());
            break;
        }
    }
    assert!(retry_turn_inputs.lock().unwrap().is_empty());

    // 3. Explicit user confirmation (`ConfirmDisconnectRetry`) -> resumes & sends original prompt once!
    handle
        .try_send(UiCommand::ConfirmDisconnectRetry {
            thread_id: local_tid.clone(),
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
    assert_eq!(
        retry_turn_inputs.lock().unwrap().as_slice(),
        &["第一轮断连待重试消息".to_string()]
    );

    // 4. Trigger second disconnect and exercise explicit `DismissDisconnectRetry` (zero resend).
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(local_tid.clone()),
            content: "第二轮断连后用户选择放弃".into(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-6-luna".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    loop {
        if matches!(
            wait_event(&handle, &mut guard).event,
            CoreEvent::DisconnectCheckPending { .. }
        ) {
            break;
        }
    }
    handle
        .try_send(UiCommand::CheckDisconnectRecovery {
            thread_id: local_tid.clone(),
        })
        .unwrap();
    loop {
        if matches!(
            wait_event(&handle, &mut guard).event,
            CoreEvent::DisconnectRetryPrompt { .. }
        ) {
            break;
        }
    }
    handle
        .try_send(UiCommand::DismissDisconnectRetry {
            thread_id: local_tid.clone(),
        })
        .unwrap();
    loop {
        if let CoreEvent::DisconnectRecoveryResolved {
            accepted_by_native, ..
        } = wait_event(&handle, &mut guard).event
        {
            assert!(!accepted_by_native);
            break;
        }
    }

    // Confirm no duplicate resend happened on dismiss, and SQLite has exactly 2 UserMessages total.
    assert_eq!(retry_turn_inputs.lock().unwrap().len(), 2);
    handle.shutdown();

    let db = WorkbenchDb::open(&db_path).unwrap();
    let tail = db.load_transcript_tail(&local_tid, 40).unwrap();
    let user_msgs: Vec<_> = tail
        .items
        .iter()
        .filter(|s| matches!(s.item, TranscriptItem::UserMessage { .. }))
        .collect();
    assert_eq!(
        user_msgs.len(),
        2,
        "ConfirmDisconnectRetry must not duplicate UserMessage rows in SQLite"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn core_runtime_m109_rejecting_command_and_file_approvals_allows_subsequent_turn_start() {
    use std::io::{BufRead, BufReader, Write};

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-m109-reject-next-test-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let db_path = dir.join("workbench.db");

    let decisions_seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let turns_seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let decisions_f = Arc::clone(&decisions_seen);
    let turns_f = Arc::clone(&turns_seen);

    let factory: CodexClientFactory = Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let decisions = Arc::clone(&decisions_f);
        let turns = Arc::clone(&turns_f);

        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let mut turn_num = 0usize;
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
                if msg.get("method").is_none() && msg.get("result").is_some() {
                    let req_id = msg["id"].as_i64().unwrap_or(0);
                    let decision = msg["result"]["decision"]
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    decisions.lock().unwrap().push(format!("{req_id}:{decision}"));
                    if req_id == 401 {
                        // After command approval rejected, ask for file change approval next.
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": 402,
                                "method": "item/fileChange/requestApproval",
                                "params": {
                                    "threadId": "codex-m109-reject",
                                    "turnId": "turn-rej-1",
                                    "itemId": "edit-402",
                                    "reason": "write Cargo.toml"
                                }
                            }),
                        );
                    } else if req_id == 402 {
                        // After file change approval rejected, finish turn 1 cleanly.
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": "codex-m109-reject",
                                    "turn": { "id": "turn-rej-1", "status": "completed", "items": [], "durationMs": 40 }
                                }
                            }),
                        );
                    }
                    continue;
                }

                let method = msg["method"].as_str().unwrap_or("");
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": { "userAgent": "mock/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                        }),
                    ),
                    "initialized" => {}
                    "thread/start" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": { "thread": { "id": "codex-m109-reject" }, "model": "gpt-6-luna" }
                        }),
                    ),
                    "turn/start" => {
                        turn_num += 1;
                        let text = msg["params"]["input"][0]["text"]
                            .as_str()
                            .unwrap()
                            .to_string();
                        turns.lock().unwrap().push(text);
                        let turn_id = format!("turn-rej-{turn_num}");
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
                                "method": "turn/started",
                                "params": { "threadId": "codex-m109-reject", "turn": { "id": turn_id, "status": "inProgress", "items": [] } }
                            }),
                        );
                        if turn_num == 1 {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": 401,
                                    "method": "item/commandExecution/requestApproval",
                                    "params": {
                                        "threadId": "codex-m109-reject",
                                        "turnId": "turn-rej-1",
                                        "itemId": "cmd-401",
                                        "command": "rm -rf build"
                                    }
                                }),
                            );
                        } else {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "item/completed",
                                    "params": {
                                        "threadId": "codex-m109-reject",
                                        "turnId": turn_id,
                                        "item": { "id": "a-rej-2", "type": "agentMessage", "text": "拒绝审批后第二轮正常执行完成。" }
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/completed",
                                    "params": {
                                        "threadId": "codex-m109-reject",
                                        "turn": { "id": turn_id, "status": "completed", "items": [], "durationMs": 30 }
                                    }
                                }),
                            );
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
            path: r"D:\Projects\m109-reject".into(),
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
            content: "第一轮触发命令和文件审批".into(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-6-luna".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut local_tid = String::new();
    let cmd_iid = loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => local_tid = thread.id,
            CoreEvent::InteractionRequested { item, .. } => {
                break item.item.interaction_id().unwrap().to_string();
            }
            _ => {}
        }
    };

    // Reject command approval -> wait for file change approval.
    handle
        .try_send(UiCommand::ResolveApproval {
            thread_id: local_tid.clone(),
            interaction_id: cmd_iid,
            approved: false,
            note: Some("拒绝危险命令".into()),
        })
        .unwrap();

    let file_iid = loop {
        if let CoreEvent::InteractionRequested { item, .. } =
            wait_event(&handle, &mut guard).event
        {
            break item.item.interaction_id().unwrap().to_string();
        }
    };

    // Reject file change approval -> wait for turn 1 completion.
    handle
        .try_send(UiCommand::ResolveApproval {
            thread_id: local_tid.clone(),
            interaction_id: file_iid,
            approved: false,
            note: Some("拒绝改文件".into()),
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

    // Now send Turn 2 on the same thread -> must dispatch `turn/start` cleanly!
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(local_tid.clone()),
            content: "拒绝后继续发出下一轮".into(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-6-luna".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut saw_turn2_answer = false;
    loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::TranscriptItemUpserted { item, .. } if item.item.id() == "a-rej-2" => {
                saw_turn2_answer = true;
            }
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } if saw_turn2_answer => break,
            _ => {}
        }
    }

    assert_eq!(
        decisions_seen.lock().unwrap().as_slice(),
        &["401:decline".to_string(), "402:decline".to_string()]
    );
    assert_eq!(
        turns_seen.lock().unwrap().as_slice(),
        &[
            "第一轮触发命令和文件审批".to_string(),
            "拒绝后继续发出下一轮".to_string()
        ]
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn core_runtime_m109_stop_turn_interrupt_allows_subsequent_turn_start() {
    use std::io::{BufRead, BufReader, Write};

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-m109-stop-next-test-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let db_path = dir.join("workbench.db");

    let interrupted_turns = Arc::new(Mutex::new(Vec::<String>::new()));
    let turns_seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let interrupted_f = Arc::clone(&interrupted_turns);
    let turns_f = Arc::clone(&turns_seen);

    let factory: CodexClientFactory = Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let interrupted = Arc::clone(&interrupted_f);
        let turns = Arc::clone(&turns_f);

        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let mut turn_num = 0usize;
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
                            "result": { "userAgent": "mock/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                        }),
                    ),
                    "initialized" => {}
                    "thread/start" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": { "thread": { "id": "codex-m109-stop" }, "model": "gpt-6-luna" }
                        }),
                    ),
                    "turn/start" => {
                        turn_num += 1;
                        let text = msg["params"]["input"][0]["text"]
                            .as_str()
                            .unwrap()
                            .to_string();
                        turns.lock().unwrap().push(text);
                        let turn_id = format!("turn-stop-{turn_num}");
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
                                "method": "turn/started",
                                "params": { "threadId": "codex-m109-stop", "turn": { "id": turn_id, "status": "inProgress", "items": [] } }
                            }),
                        );
                        if turn_num == 1 {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "item/agentMessage/delta",
                                    "params": { "threadId": "codex-m109-stop", "turnId": "turn-stop-1", "itemId": "a-stop-1", "delta": "正在输出…" }
                                }),
                            );
                        } else {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "item/completed",
                                    "params": {
                                        "threadId": "codex-m109-stop",
                                        "turnId": turn_id,
                                        "item": { "id": "a-stop-2", "type": "agentMessage", "text": "停止中断后下一轮正常完成！" }
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/completed",
                                    "params": {
                                        "threadId": "codex-m109-stop",
                                        "turn": { "id": turn_id, "status": "completed", "items": [], "durationMs": 25 }
                                    }
                                }),
                            );
                        }
                    }
                    "turn/interrupt" => {
                        let tid = msg["params"]["turnId"].as_str().unwrap().to_string();
                        interrupted.lock().unwrap().push(tid.clone());
                        send(&mut w, serde_json::json!({ "id": id.unwrap(), "result": {} }));
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": "codex-m109-stop",
                                    "turn": { "id": tid, "status": "interrupted", "items": [], "durationMs": 15 }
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

    let handle = CoreRuntime::spawn_file_with_codex_factory(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        factory,
    );
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: r"D:\Projects\m109-stop".into(),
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
            content: "第一轮将被手动停止".into(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-6-luna".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut local_tid = String::new();
    loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => local_tid = thread.id,
            CoreEvent::StreamTextDelta { .. } => break,
            _ => {}
        }
    }

    handle
        .try_send(UiCommand::StopTurn {
            thread_id: local_tid.clone(),
        })
        .unwrap();
    let mut saw_stopped = false;
    let mut saw_idle = false;
    while !(saw_stopped && saw_idle) {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::TurnStopped { .. } => saw_stopped = true,
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Idle,
                ..
            } => saw_idle = true,
            _ => {}
        }
    }

    // Send Turn 2 immediately after StopTurn -> must work cleanly!
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(local_tid),
            content: "停止后再发第二轮".into(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-6-luna".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut saw_turn2_answer = false;
    loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::TranscriptItemUpserted { item, .. } if item.item.id() == "a-stop-2" => {
                saw_turn2_answer = true;
            }
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } if saw_turn2_answer => break,
            _ => {}
        }
    }

    assert_eq!(
        interrupted_turns.lock().unwrap().as_slice(),
        &["turn-stop-1".to_string()]
    );
    assert_eq!(
        turns_seen.lock().unwrap().as_slice(),
        &[
            "第一轮将被手动停止".to_string(),
            "停止后再发第二轮".to_string()
        ]
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn core_runtime_m109_restart_same_sqlite_resumes_original_native_session_id() {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::AtomicUsize;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-m109-restart-resume-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let db_path = dir.join("workbench.db");

    // --- Session 1: Create thread, start native session "codex-restart-sess-99", complete turn 1, shutdown. ---
    let factory1: CodexClientFactory = Arc::new(|| {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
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
                let method = msg["method"].as_str().unwrap_or("");
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": { "userAgent": "mock/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                        }),
                    ),
                    "initialized" => {}
                    "thread/start" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": { "thread": { "id": "codex-restart-sess-99" }, "model": "gpt-6-luna" }
                        }),
                    ),
                    "turn/start" => {
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "turn": { "id": "turn-s1-1", "status": "inProgress", "items": [] } }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "item/completed",
                                "params": {
                                    "threadId": "codex-restart-sess-99",
                                    "turnId": "turn-s1-1",
                                    "item": { "id": "a-s1-1", "type": "agentMessage", "text": "重启前第一轮回复。" }
                                }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": "codex-restart-sess-99",
                                    "turn": { "id": "turn-s1-1", "status": "completed", "items": [], "durationMs": 40 }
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

    let handle1 = CoreRuntime::spawn_file_with_codex_factory(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        factory1,
    );
    let mut guard1 = EventSeqGuard::new();
    handle1
        .try_send(UiCommand::OpenWorkspace {
            path: r"D:\Projects\m109-restart".into(),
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
            content: "重启前第一轮提问".into(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-6-luna".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut local_tid = String::new();
    loop {
        match wait_event(&handle1, &mut guard1).event {
            CoreEvent::PromptSubmitted { thread, .. } => local_tid = thread.id,
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } => break,
            _ => {}
        }
    }
    handle1.shutdown();

    // --- Session 2: Reopen exact same SQLite DB -> zero spawns on LoadInitialState / SelectThread,
    //     then SubmitPrompt resumes "codex-restart-sess-99" via `thread/resume` (never `thread/start`)! ---
    let spawns_s2 = Arc::new(AtomicUsize::new(0));
    let resumed_ids = Arc::new(Mutex::new(Vec::<String>::new()));
    let started_count_s2 = Arc::new(AtomicUsize::new(0));
    let spawns_s2_f = Arc::clone(&spawns_s2);
    let resumed_f = Arc::clone(&resumed_ids);
    let started_f = Arc::clone(&started_count_s2);

    let factory2: CodexClientFactory = Arc::new(move || {
        spawns_s2_f.fetch_add(1, Ordering::SeqCst);
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let resumed = Arc::clone(&resumed_f);
        let started = Arc::clone(&started_f);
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
                let method = msg["method"].as_str().unwrap_or("");
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": { "userAgent": "mock/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                        }),
                    ),
                    "initialized" => {}
                    "thread/start" => {
                        started.fetch_add(1, Ordering::SeqCst);
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "thread": { "id": "unexpected-new-thread" }, "model": "gpt-6-luna" }
                            }),
                        );
                    }
                    "thread/resume" => {
                        let tid = msg["params"]["threadId"].as_str().unwrap().to_string();
                        resumed.lock().unwrap().push(tid.clone());
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "thread": { "id": tid }, "model": "gpt-6-luna" }
                            }),
                        );
                    }
                    "turn/start" => {
                        let tid = msg["params"]["threadId"].as_str().unwrap().to_string();
                        assert_eq!(tid, "codex-restart-sess-99");
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "turn": { "id": "turn-s2-1", "status": "inProgress", "items": [] } }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "item/completed",
                                "params": {
                                    "threadId": tid,
                                    "turnId": "turn-s2-1",
                                    "item": { "id": "a-s2-1", "type": "agentMessage", "text": "重启后原会话续聊成功！" }
                                }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": tid,
                                    "turn": { "id": "turn-s2-1", "status": "completed", "items": [], "durationMs": 35 }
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

    let handle2 = CoreRuntime::spawn_file_with_codex_factory(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        factory2,
    );
    let mut guard2 = EventSeqGuard::new();

    handle2
        .try_send(UiCommand::LoadInitialState {
            thread_page_size: 20,
        })
        .unwrap();
    match wait_event(&handle2, &mut guard2).event {
        CoreEvent::InitialStateLoaded(snap) => {
            assert_eq!(snap.threads_page.threads.len(), 1);
            assert_eq!(snap.threads_page.threads[0].id, local_tid);
            assert_eq!(
                snap.threads_page.threads[0].native_session_id.as_deref(),
                Some("codex-restart-sess-99")
            );
        }
        other => panic!("expected InitialStateLoaded, got {other:?}"),
    }
    assert_eq!(spawns_s2.load(Ordering::SeqCst), 0);

    handle2
        .try_send(UiCommand::SelectThread {
            thread_id: local_tid.clone(),
            tail_limit: 40,
        })
        .unwrap();
    match wait_event(&handle2, &mut guard2).event {
        CoreEvent::ThreadSelected { tail_page, .. } => {
            assert!(tail_page.items.iter().any(|s| s.item.id() == "a-s1-1"));
        }
        other => panic!("expected ThreadSelected, got {other:?}"),
    }
    assert_eq!(spawns_s2.load(Ordering::SeqCst), 0);

    handle2
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(local_tid),
            content: "重启后继续聊原会话".into(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-6-luna".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut saw_s2_reply = false;
    loop {
        match wait_event(&handle2, &mut guard2).event {
            CoreEvent::TranscriptItemUpserted { item, .. } if item.item.id() == "a-s2-1" => {
                saw_s2_reply = true;
            }
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } if saw_s2_reply => break,
            _ => {}
        }
    }

    assert_eq!(spawns_s2.load(Ordering::SeqCst), 1);
    assert_eq!(started_count_s2.load(Ordering::SeqCst), 0);
    assert_eq!(
        resumed_ids.lock().unwrap().as_slice(),
        &["codex-restart-sess-99".to_string()]
    );

    handle2.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn core_runtime_r010_reclaim_guards_refresh_models_stop_turn_queued_failed_start_and_job_err() {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::AtomicUsize;

    // 1. R-010: `alive_pids()` Err during reclaim teardown must fail explicitly, never silently become empty!
    let (ok, rem, err) = evaluate_reclaim_teardown_result(
        Ok(()),
        Some(Err(crate::process::JobError {
            message: "Win32 QueryInformationJobObject error 6".into(),
        })),
    );
    assert!(!ok);
    assert!(rem.is_empty());
    assert!(
        err.as_deref()
            .is_some_and(|m| m.contains("核对 Job Object 存活子进程失败")),
        "expected explicit JobError detail, got {err:?}"
    );

    // 2. Live CoreRuntime test covering:
    //    - Failed `thread/start` must NOT pollute `codex_hosted_threads` (subsequent reclaim succeeds)
    //    - During `Reclaiming`, `RefreshModels` is rejected without spawning a 2nd Codex process
    //    - During `Reclaiming`, `StopTurn` drops that thread's queued prompt so post-reclaim does NOT spawn!
    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-r010-guards-test-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let db_path = dir.join("workbench.db");

    let spawn_count = Arc::new(AtomicUsize::new(0));
    let (eof_reached_tx, eof_reached_rx) = flume::bounded::<()>(1);
    let (release_eof_tx, release_eof_rx) = flume::bounded::<()>(1);
    let spawn_count_f = Arc::clone(&spawn_count);

    let factory: CodexClientFactory = Arc::new(move || {
        let nth = spawn_count_f.fetch_add(1, Ordering::SeqCst) + 1;
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let eof_tx = eof_reached_tx.clone();
        let rel_rx = release_eof_rx.clone();

        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let mut thread_start_calls = 0usize;
            let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            loop {
                line.clear();
                if br.read_line(&mut line).unwrap_or(0) == 0 {
                    if nth == 1 {
                        let _ = eof_tx.send(());
                        let _ = rel_rx.recv_timeout(Duration::from_secs(5));
                    }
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
                            "result": { "userAgent": "mock/0.177", "codexHome": "C:\\codex", "platformFamily": "windows", "platformOs": "windows" }
                        }),
                    ),
                    "initialized" => {}
                    "thread/start" => {
                        thread_start_calls += 1;
                        if thread_start_calls == 1 {
                            // First thread/start fails with RPC error -> must NOT stick in codex_hosted_threads!
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "error": { "code": -32000, "message": "simulated thread/start failure" }
                                }),
                            );
                        } else {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "thread": { "id": "codex-r010-ok-1" }, "model": "gpt-6-luna" }
                                }),
                            );
                        }
                    }
                    "turn/start" => {
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "turn": { "id": "turn-r010-1", "status": "inProgress", "items": [] } }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": "codex-r010-ok-1",
                                    "turn": { "id": "turn-r010-1", "status": "completed", "items": [], "durationMs": 20 }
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

    let handle = CoreRuntime::spawn_file_with_codex_factory(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        factory,
    );
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: r"D:\Projects\r010-guards".into(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    // Step A: Submit prompt on thread 1 whose `thread/start` fails.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "首次建线程失败测试".into(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-6-luna".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    loop {
        if let CoreEvent::Error { operation, .. } = wait_event(&handle, &mut guard).event
            && operation == "CodexSubmitPrompt"
        {
            break;
        }
    }

    // Step B: Submit prompt on thread 2 which succeeds & completes cleanly.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "第二个线程正常完成".into(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-6-luna".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut ok_tid = String::new();
    loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => ok_tid = thread.id,
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } => break,
            _ => {}
        }
    }

    // Step C: Trigger ReclaimIdleProcess -> MUST pass (not blocked by failed thread 1!).
    handle
        .try_send(UiCommand::ReclaimIdleProcess {
            harness: HarnessKind::Codex,
        })
        .unwrap();
    loop {
        if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
        {
            assert_eq!(
                report.phase,
                ReclaimPhase::Reclaiming,
                "failed thread/start must not block subsequent reclaim: {report:?}"
            );
            break;
        }
    }
    eof_reached_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("reclaim must close old server stdin");

    // Step D: During `Reclaiming`, `RefreshModels` MUST be rejected without spawning a 2nd Codex!
    handle
        .try_send(UiCommand::RefreshModels {
            harness: HarnessKind::Codex,
        })
        .unwrap();
    loop {
        if let CoreEvent::Error { operation, message } = wait_event(&handle, &mut guard).event
            && operation == "RefreshModels"
        {
            assert!(message.contains("回收"), "{message}");
            break;
        }
    }
    assert_eq!(spawn_count.load(Ordering::SeqCst), 1);

    // Step E: Queue a prompt mid-reclaim, then immediately `StopTurn` on that thread ->
    //         MUST drop the queued prompt so completing reclaim does NOT spawn a 2nd Codex!
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(ok_tid.clone()),
            content: "回收途中发送但随即被停止".into(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-6-luna".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    loop {
        if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
            && report.queued_prompts == 1
        {
            break;
        }
    }

    handle
        .try_send(UiCommand::StopTurn { thread_id: ok_tid })
        .unwrap();
    let mut saw_queue_dropped = false;
    let mut saw_turn_stopped = false;
    while !(saw_queue_dropped && saw_turn_stopped) {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ProcessReclaimUpdated(report) if report.queued_prompts == 0 => {
                saw_queue_dropped = true;
            }
            CoreEvent::TurnStopped { .. } => saw_turn_stopped = true,
            _ => {}
        }
    }

    // Release old server teardown -> finishes cleanly with 0 queued prompts & ZERO 2nd spawn!
    release_eof_tx.send(()).unwrap();
    loop {
        if let CoreEvent::ProcessReclaimUpdated(report) = wait_event(&handle, &mut guard).event
            && report.phase == ReclaimPhase::Reclaimed
        {
            assert_eq!(report.queued_prompts, 0);
            break;
        }
    }
    assert_eq!(
        spawn_count.load(Ordering::SeqCst),
        1,
        "stopped queued prompt must never spawn a fresh Codex process after reclaim"
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v3_04_codex_runtime_enforces_strict_model_and_effort_and_propagates_delegate_config() {
    use std::io::{BufRead, BufReader, Write};

    type SeenTurn = (Option<String>, Option<String>);
    let seen_turns: Arc<Mutex<Vec<SeenTurn>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_turns_srv = Arc::clone(&seen_turns);

    let factory: CodexClientFactory = Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let seen = Arc::clone(&seen_turns_srv);

        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let mut thread_seq = 0usize;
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
                            "result": {
                                "userAgent": "mock-codex/0.177.0",
                                "codexHome": "C:\\codex",
                                "platformFamily": "windows",
                                "platformOs": "windows"
                            }
                        }),
                    ),
                    "model/list" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": {
                                "data": [
                                    {
                                        "id": "gpt-5.3-codex",
                                        "model": "gpt-5.3-codex",
                                        "displayName": "GPT-5.3 Codex",
                                        "description": "Strict reasoning model",
                                        "defaultReasoningEffort": "high",
                                        "supportedReasoningEfforts": ["low", "high"],
                                        "isDefault": true,
                                        "hidden": false
                                    }
                                ],
                                "nextCursor": null
                            }
                        }),
                    ),
                    "thread/start" => {
                        thread_seq += 1;
                        let tid = format!("codex-v304-{thread_seq}");
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": {
                                    "thread": { "id": tid },
                                    "model": msg["params"].get("model").cloned().unwrap_or(serde_json::json!("gpt-5.3-codex")),
                                    "cwd": msg["params"]["cwd"]
                                }
                            }),
                        );
                    }
                    "turn/start" => {
                        let tid = msg["params"]["threadId"].as_str().unwrap().to_string();
                        let model = msg["params"]
                            .get("model")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_string);
                        let effort = msg["params"]
                            .get("effort")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_string);
                        seen.lock().unwrap().push((model, effort));
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "turn": { "id": "turn-1", "status": "inProgress", "items": [] } }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/completed",
                                "params": { "threadId": tid, "turn": { "id": "turn-1", "status": "completed", "items": [] } }
                            }),
                        );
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
            path: r"D:\v3-04-codex".into(),
        })
        .unwrap();
    let ws_id = loop {
        if let CoreEvent::WorkspaceOpened { project, .. } = wait_event(&handle, &mut guard).event {
            break project.id;
        }
    };

    // Populate Codex model catalog.
    handle
        .try_send(UiCommand::RefreshModels {
            harness: HarnessKind::Codex,
        })
        .unwrap();
    loop {
        if matches!(
            wait_event(&handle, &mut guard).event,
            CoreEvent::ModelsLoaded {
                harness: HarnessKind::Codex,
                ..
            }
        ) {
            break;
        }
    }

    // 1. Explicit ThinkingLevel::Off on gpt-5.3-codex (supports only low/high) MUST fail with Error.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "should fail off".into(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-5.3-codex".into()),
            thinking_level: Some(ThinkingLevel::Off),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let off_err = loop {
        if let CoreEvent::Error { operation, message } = wait_event(&handle, &mut guard).event
            && operation == "CodexSubmitPrompt"
        {
            break message;
        }
    };
    assert!(off_err.contains("off"), "expected Off rejection error, got: {off_err}");
    assert!(
        seen_turns.lock().unwrap().is_empty(),
        "rejected Off turn must never dispatch turn/start"
    );

    // 2. Unknown model MUST fail with Error.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "should fail unknown model".into(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-nonexistent".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let unknown_err = loop {
        if let CoreEvent::Error { operation, message } = wait_event(&handle, &mut guard).event
            && operation == "CodexSubmitPrompt"
        {
            break message;
        }
    };
    assert!(
        unknown_err.contains("gpt-nonexistent"),
        "expected unknown model error, got: {unknown_err}"
    );

    // 3. Unspecified thinking_level (`None`) succeeds and omits `effort`.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "unspecified effort ok".into(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-5.3-codex".into()),
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let parent_tid = loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => break thread.id,
            _ => continue,
        }
    };
    loop {
        if matches!(
            wait_event(&handle, &mut guard).event,
            CoreEvent::ThreadStateUpdated {
                ref thread_id,
                state: ThreadRunState::Completed,
                ..
            } if thread_id == &parent_tid
        ) {
            break;
        }
    }
    assert_eq!(
        seen_turns.lock().unwrap().as_slice(),
        &[(Some("gpt-5.3-codex".into()), None)]
    );

    // 4. Local `delegate_start` passes `model_id` & `thinking_level` through to child thread & turn/start.
    let del_reply = match handle
        .control()
        .call(
            ControlRequest::ExecuteSessionTool {
                caller_thread_id: parent_tid.clone(),
                harness: HarnessKind::Codex,
                caller_principal: format!("codex:{parent_tid}"),
                command: SessionControlCommand::DelegateStart,
                arguments: serde_json::json!({
                    "request_id": "req-codex-del-model",
                    "prompt": "delegated low task",
                    "harness": "codex",
                    "model_id": "gpt-5.3-codex",
                    "thinking_level": "low"
                }),
            },
            Duration::from_secs(10),
        )
        .expect("execute delegate_start")
    {
        ControlResponse::SessionToolResult(reply) => reply,
        other => panic!("expected SessionToolResult, got {other:?}"),
    };
    assert!(del_reply.ok, "delegate_start failed: {:?}", del_reply.body);
    let child_tid = del_reply.body["delegation"]["child_thread_id"]
        .as_str()
        .expect("child_thread_id")
        .to_string();
    loop {
        if matches!(
            wait_event(&handle, &mut guard).event,
            CoreEvent::ThreadStateUpdated {
                ref thread_id,
                state: ThreadRunState::Completed,
                ..
            } if thread_id == &child_tid
        ) {
            break;
        }
    }
    assert_eq!(
        seen_turns.lock().unwrap().last(),
        Some(&(Some("gpt-5.3-codex".into()), Some("low".into())))
    );

    handle.shutdown();
}

#[test]
fn wo061_codex_command_approval_rejects_git_worktree_add_on_forbid_directory() {
    use crate::model::WorktreePolicy;
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::{AtomicBool, Ordering};

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo061-codex-wt-block-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let parent_ws = dir.join("Everything");
    let child_ws = parent_ws.join("codeg-src");
    std::fs::create_dir_all(&child_ws).unwrap();
    let db_path = dir.join("workbench.db");

    let (c2s_read, c2s_write) = std::io::pipe().unwrap();
    let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
    let saw_declined = Arc::new(AtomicBool::new(false));
    let saw_declined_srv = Arc::clone(&saw_declined);
    let child_ws_srv = child_ws.clone();

    let srv = std::thread::spawn(move || {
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
                        "result": { "serverInfo": { "name": "codex-mock", "version": "0.177.0" } }
                    }),
                ),
                "thread/start" => send(
                    &mut s2c_write,
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id.unwrap(),
                        "result": { "thread": { "id": "codex-wt-1" } }
                    }),
                ),
                "turn/start" => {
                    send(
                        &mut s2c_write,
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": { "turn": { "id": "turn-wt-1" } }
                        }),
                    );
                    send(
                        &mut s2c_write,
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "method": "turn/started",
                            "params": { "threadId": "codex-wt-1", "turn": { "id": "turn-wt-1" } }
                        }),
                    );
                    send(
                        &mut s2c_write,
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": 701,
                            "method": "item/commandExecution/requestApproval",
                            "params": {
                                "threadId": "codex-wt-1",
                                "turnId": "turn-wt-1",
                                "itemId": "cmd-wt-1",
                                "command": format!("git -C \"{}\" worktree add -b test ../test-wt", child_ws_srv.display()),
                                "cwd": child_ws_srv.to_string_lossy(),
                            }
                        }),
                    );
                    let mut reply_line = String::new();
                    if br.read_line(&mut reply_line).unwrap_or(0) > 0 {
                        let reply: serde_json::Value = serde_json::from_str(reply_line.trim()).unwrap();
                        if reply.get("id") == Some(&serde_json::json!(701))
                            && reply["result"]["decision"] == "decline"
                        {
                            saw_declined_srv.store(true, Ordering::SeqCst);
                        }
                    }
                    send(
                        &mut s2c_write,
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "method": "turn/completed",
                            "params": { "threadId": "codex-wt-1", "turn": { "id": "turn-wt-1", "status": "completed" } }
                        }),
                    );
                    break;
                }
                _ => {}
            }
            line.clear();
        }
    });

    let slot = Arc::new(Mutex::new(Some(CodexClient::from_io(
        s2c_read,
        c2s_write,
        None,
    ))));
    let factory: CodexClientFactory = Arc::new(move || {
        slot.lock()
            .unwrap()
            .take()
            .ok_or_else(|| HarnessError::new("single-use codex client consumed"))
    });
    let handle = CoreRuntime::spawn_file_with_codex_factory(
        db_path,
        CoreRuntimeConfig::default(),
        factory,
    );
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: parent_ws.to_string_lossy().into_owned(),
        })
        .unwrap();
    let parent_proj = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };
    handle
        .try_send(UiCommand::OpenWorkspace {
            path: child_ws.to_string_lossy().into_owned(),
        })
        .unwrap();
    let child_proj = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };
    handle
        .try_send(UiCommand::SetProjectWorktreePolicy {
            project_id: child_proj.id,
            policy: WorktreePolicy::Forbid,
        })
        .unwrap();
    loop {
        if let CoreEvent::ProjectWorktreePolicyUpdated { .. } = wait_event(&handle, &mut guard).event {
            break;
        }
    }

    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: parent_proj.id,
            thread_id: None,
            content: "在 codeg-src 创建 worktree".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut saw_interaction = false;
    let mut saw_notice = false;
    let dl = Instant::now() + Duration::from_secs(8);
    while Instant::now() < dl {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::InteractionRequested { .. } => saw_interaction = true,
            CoreEvent::TranscriptItemAppended { item, .. } => {
                if let TranscriptItem::SystemNotice { content, .. } = item.item
                    && content.contains("worktree_forbidden_by_project_policy")
                {
                    saw_notice = true;
                }
            }
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } => break,
            _ => {}
        }
    }
    assert!(!saw_interaction);
    assert!(saw_notice);
    assert!(saw_declined.load(Ordering::SeqCst));

    handle.shutdown();
    let _ = srv.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo_057_is_codex_config_warning_classifies_static_config_and_runtime_warnings() {
    use super::super::codex_events::is_codex_config_warning;

    assert!(is_codex_config_warning(
        "Codex is ignoring 2 unrecognized configuration settings in C:\\Users\\demo\\.codex\\config.toml"
    ));
    assert!(is_codex_config_warning(
        "Unrecognized configuration setting `foo` in profile"
    ));
    assert!(is_codex_config_warning(
        "Found DEPRECATED SETTINGS in user config"
    ));
    assert!(is_codex_config_warning(
        "Warning loading ~/.codex/CONFIG.TOML"
    ));
    assert!(is_codex_config_warning(
        "Unknown configuration key `experimental_bar`"
    ));

    assert!(!is_codex_config_warning("sandbox warning"));
    assert!(!is_codex_config_warning("rate limit approaching for turn"));
    assert!(!is_codex_config_warning("command execution timed out"));
    assert!(!is_codex_config_warning(""));
}

#[test]
fn wo_057_codex_config_warning_emits_non_persisted_event_while_runtime_warning_persists_notice() {
    use std::io::{BufRead, BufReader, Write};

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo057-codex-warn-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let ws = dir.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let db_path = dir.join("workbench.db");

    let config_warning_msg =
        "Codex is ignoring 2 unrecognized configuration settings in C:\\Users\\demo\\.codex\\config.toml";
    let runtime_warning_msg = "sandbox warning";

    let (c2s_read, c2s_write) = std::io::pipe().unwrap();
    let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
    let config_warning_srv = config_warning_msg.to_string();
    let runtime_warning_srv = runtime_warning_msg.to_string();

    let srv = std::thread::spawn(move || {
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
                        "result": { "serverInfo": { "name": "codex-mock", "version": "0.177.0" } }
                    }),
                ),
                "thread/start" => send(
                    &mut s2c_write,
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id.unwrap(),
                        "result": { "thread": { "id": "codex-warn-1" } }
                    }),
                ),
                "turn/start" => {
                    send(
                        &mut s2c_write,
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": { "turn": { "id": "turn-warn-1" } }
                        }),
                    );
                    send(
                        &mut s2c_write,
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "method": "turn/started",
                            "params": { "threadId": "codex-warn-1", "turn": { "id": "turn-warn-1" } }
                        }),
                    );
                    send(
                        &mut s2c_write,
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "method": "warning",
                            "params": { "threadId": "codex-warn-1", "message": config_warning_srv }
                        }),
                    );
                    send(
                        &mut s2c_write,
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "method": "warning",
                            "params": { "threadId": "codex-warn-1", "message": runtime_warning_srv }
                        }),
                    );
                    send(
                        &mut s2c_write,
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "method": "turn/completed",
                            "params": { "threadId": "codex-warn-1", "turn": { "id": "turn-warn-1", "status": "completed" } }
                        }),
                    );
                    break;
                }
                _ => {}
            }
            line.clear();
        }
    });

    let slot = Arc::new(Mutex::new(Some(CodexClient::from_io(
        s2c_read,
        c2s_write,
        None,
    ))));
    let factory: CodexClientFactory = Arc::new(move || {
        slot.lock()
            .unwrap()
            .take()
            .ok_or_else(|| HarnessError::new("single-use codex client consumed"))
    });
    let handle = CoreRuntime::spawn_file_with_codex_factory(
        db_path.clone(),
        CoreRuntimeConfig::default().with_control_pipe(false),
        factory,
    );
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: ws.to_string_lossy().into_owned(),
        })
        .unwrap();
    let proj = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: proj.id,
            thread_id: None,
            content: "hello".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut local_tid = None;
    let mut saw_config_warning_event = false;
    let mut saw_config_notice = false;
    let mut saw_runtime_notice = false;
    let dl = Instant::now() + Duration::from_secs(8);
    while Instant::now() < dl {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => {
                local_tid = Some(thread.id);
            }
            CoreEvent::CodexConfigWarning { message } => {
                assert_eq!(message, config_warning_msg);
                saw_config_warning_event = true;
            }
            CoreEvent::TranscriptItemAppended { item, .. } => {
                if let TranscriptItem::SystemNotice { content, .. } = item.item {
                    if content.contains("unrecognized configuration settings")
                        || content.contains("config.toml")
                    {
                        saw_config_notice = true;
                    }
                    if content == format!("Codex 警告：{runtime_warning_msg}") {
                        saw_runtime_notice = true;
                    }
                }
            }
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } => break,
            _ => {}
        }
    }

    assert!(saw_config_warning_event);
    assert!(!saw_config_notice);
    assert!(saw_runtime_notice);

    // Double-check SQLite transcript persistence: runtime warning persisted, static config warning absent.
    let tid = local_tid.expect("local thread id should be recorded");
    handle
        .try_send(UiCommand::SelectThread {
            thread_id: tid,
            tail_limit: 50,
        })
        .unwrap();
    let persisted_items = loop {
        if let CoreEvent::ThreadSelected { tail_page, .. } = wait_event(&handle, &mut guard).event {
            break tail_page.items;
        }
    };
    assert!(
        persisted_items.iter().all(|seq_item| {
            !matches!(
                &seq_item.item,
                TranscriptItem::SystemNotice { content, .. }
                    if content.contains("config.toml")
                        || content.contains("unrecognized configuration settings")
            )
        }),
        "static config warning must never be persisted to SQLite transcript"
    );
    assert!(
        persisted_items.iter().any(|seq_item| {
            matches!(
                &seq_item.item,
                TranscriptItem::SystemNotice { content, .. }
                    if content == &format!("Codex 警告：{runtime_warning_msg}")
            )
        }),
        "runtime warning notice must remain persisted to SQLite transcript"
    );

    handle.shutdown();
    let _ = srv.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo_088_codex_stage_permission_switch_turn_override_and_resume_preserves_policy() {
    use std::io::{BufRead, BufReader, Write};

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo088-perm-{}",
        unix_epoch_ms()
    ));
    let ws = dir.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let db_path = dir.join("workbench.db");

    let recorded = Arc::new(Mutex::new(Vec::<(String, serde_json::Value)>::new()));

    let make_factory = |rec: Arc<Mutex<Vec<(String, serde_json::Value)>>>| -> CodexClientFactory {
        Arc::new(move || {
            let (c2s_read, c2s_write) = std::io::pipe().unwrap();
            let (s2c_read, s2c_write) = std::io::pipe().unwrap();
            let rec_srv = Arc::clone(&rec);
            thread::spawn(move || {
                let mut br = BufReader::new(c2s_read);
                let mut w = s2c_write;
                let mut line = String::new();
                let mut turn_n = 0u32;
                let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                    let s = serde_json::to_string(&val).unwrap();
                    let _ = w.write_all(s.as_bytes());
                    let _ = w.write_all(b"\n");
                    let _ = w.flush();
                };
                while br.read_line(&mut line).unwrap_or(0) > 0 {
                    let msg: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                    let method = msg["method"].as_str().unwrap_or("").to_string();
                    let id = msg.get("id").cloned();
                    let params = msg["params"].clone();
                    if matches!(method.as_str(), "thread/start" | "thread/resume" | "turn/start") {
                        rec_srv.lock().unwrap().push((method.clone(), params.clone()));
                    }
                    match method.as_str() {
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
                        "thread/start" => send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": {
                                    "thread": { "id": "codex-wo088-1" },
                                    "approvalPolicy": params["approvalPolicy"],
                                    "sandbox": params["sandbox"]
                                }
                            }),
                        ),
                        "thread/resume" => send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": {
                                    "thread": { "id": "codex-wo088-1" },
                                    "approvalPolicy": params["approvalPolicy"],
                                    "approvalsReviewer": params["approvalsReviewer"],
                                    "sandbox": params["sandbox"]
                                }
                            }),
                        ),
                        "turn/start" => {
                            turn_n += 1;
                            let tid = format!("turn-wo088-{turn_n}");
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "turn": { "id": tid, "status": "inProgress", "items": [] } }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/completed",
                                    "params": {
                                        "threadId": "codex-wo088-1",
                                        "turn": { "id": tid, "status": "completed", "items": [] }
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
        })
    };

    let (ws_id, local_tid) = {
        let handle = CoreRuntime::spawn_file_with_codex_factory(
            db_path.clone(),
            CoreRuntimeConfig::default().with_control_pipe(false),
            make_factory(Arc::clone(&recorded)),
        );
        let mut guard = EventSeqGuard::new();
        handle
            .try_send(UiCommand::OpenWorkspace {
                path: ws.to_string_lossy().into_owned(),
            })
            .unwrap();
        let ws_id = match wait_event(&handle, &mut guard).event {
            CoreEvent::WorkspaceOpened { project, .. } => project.id,
            other => panic!("expected WorkspaceOpened, got {other:?}"),
        };

        // 1. Stage full-access before submitting brand-new Codex thread.
        handle
            .try_send(UiCommand::StageNewCodexThreadPermission {
                mode_id: Some(crate::model::CODEX_MODE_FULL_ACCESS.to_string()),
            })
            .unwrap();
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "first full-access turn".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        let mut local_tid = None;
        let dl = Instant::now() + Duration::from_secs(8);
        while Instant::now() < dl {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::PromptSubmitted { thread, .. } => {
                    assert_eq!(
                        thread.permission_mode.as_deref(),
                        Some(crate::model::CODEX_MODE_FULL_ACCESS)
                    );
                    local_tid = Some(thread.id);
                }
                CoreEvent::ThreadStateUpdated {
                    state: ThreadRunState::Completed,
                    ..
                } => break,
                CoreEvent::Error { operation, message } => {
                    panic!("unexpected error: {operation}: {message}");
                }
                _ => {}
            }
        }
        let tid = local_tid.expect("local_tid");

        // 2. Switch existing thread to codex-ask (DB + event only, NO RPC), then submit turn 2.
        handle
            .try_send(UiCommand::SetThreadPermissionMode {
                thread_id: tid.clone(),
                mode_id: crate::model::CODEX_MODE_ASK.to_string(),
            })
            .unwrap();
        loop {
            if let CoreEvent::SessionModeUpdated { thread_id, mode_id } =
                wait_event(&handle, &mut guard).event
            {
                assert_eq!(thread_id, tid);
                assert_eq!(mode_id, crate::model::CODEX_MODE_ASK);
                break;
            }
        }

        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: Some(tid.clone()),
                content: "second ask turn".into(),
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
        handle.shutdown();
        (ws_id, tid)
    };

    // 3. Cold restart on same SQLite DB: thread/resume MUST carry codex-ask policy!
    {
        let handle = CoreRuntime::spawn_file_with_codex_factory(
            db_path.clone(),
            CoreRuntimeConfig::default().with_control_pipe(false),
            make_factory(Arc::clone(&recorded)),
        );
        let mut guard = EventSeqGuard::new();
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id,
                thread_id: Some(local_tid),
                content: "third resumed ask turn".into(),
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
        handle.shutdown();
    }

    let log = recorded.lock().unwrap().clone();
    assert_eq!(log.len(), 5, "expected start, turn1, turn2, resume, turn3: {log:?}");
    assert_eq!(log[0].0, "thread/start");
    assert_eq!(log[0].1["approvalPolicy"], "never");
    assert_eq!(log[0].1["sandbox"], "danger-full-access");
    assert!(log[0].1.get("approvalsReviewer").is_none());

    assert_eq!(log[1].0, "turn/start");
    assert_eq!(log[1].1["approvalPolicy"], "never");
    assert_eq!(
        log[1].1["sandboxPolicy"],
        serde_json::json!({ "type": "dangerFullAccess" })
    );

    assert_eq!(log[2].0, "turn/start");
    assert_eq!(log[2].1["approvalPolicy"], "on-request");
    assert_eq!(log[2].1["approvalsReviewer"], "user");
    assert_eq!(
        log[2].1["sandboxPolicy"],
        serde_json::json!({ "type": "readOnly" })
    );

    assert_eq!(log[3].0, "thread/resume");
    assert_eq!(log[3].1["approvalPolicy"], "on-request");
    assert_eq!(log[3].1["approvalsReviewer"], "user");
    assert_eq!(log[3].1["sandbox"], "read-only");

    assert_eq!(log[4].0, "turn/start");
    assert_eq!(log[4].1["approvalPolicy"], "on-request");
    assert_eq!(log[4].1["approvalsReviewer"], "user");
    assert_eq!(
        log[4].1["sandboxPolicy"],
        serde_json::json!({ "type": "readOnly" })
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo_088_codex_turn_steer_fallback_archived_resume_rate_limits_and_context_usage() {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::AtomicUsize;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo088-p1-{}",
        unix_epoch_ms()
    ));
    let ws = dir.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let db_path = dir.join("workbench.db");

    let steer_calls = Arc::new(AtomicUsize::new(0));
    let unarchive_calls = Arc::new(AtomicUsize::new(0));
    let resume_calls = Arc::new(AtomicUsize::new(0));
    let turn_start_prompts = Arc::new(Mutex::new(Vec::<String>::new()));

    let steer_c = Arc::clone(&steer_calls);
    let unarchive_c = Arc::clone(&unarchive_calls);
    let resume_c = Arc::clone(&resume_calls);
    let prompts_c = Arc::clone(&turn_start_prompts);

    let factory: CodexClientFactory = Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let steer_srv = Arc::clone(&steer_c);
        let unarchive_srv = Arc::clone(&unarchive_c);
        let resume_srv = Arc::clone(&resume_c);
        let prompts_srv = Arc::clone(&prompts_c);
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
                                "userAgent": "mock-codex/0.177.0",
                                "codexHome": "C:\\codex",
                                "platformFamily": "windows",
                                "platformOs": "windows"
                            }
                        }),
                    ),
                    "initialized" => {}
                    "thread/resume" => {
                        let n = resume_srv.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "error": {
                                        "code": -32600,
                                        "message": "thread codex-arch-1 is archived"
                                    }
                                }),
                            );
                        } else {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "thread": { "id": "codex-arch-1" } }
                                }),
                            );
                        }
                    }
                    "thread/unarchive" => {
                        unarchive_srv.fetch_add(1, Ordering::SeqCst);
                        send(&mut w, serde_json::json!({ "id": id.unwrap(), "result": {} }));
                    }
                    "turn/start" => {
                        let prompt = msg["params"]["input"][0]["text"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        prompts_srv.lock().unwrap().push(prompt.clone());
                        if prompt == "turn-one" {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "turn": { "id": "turn-1", "status": "inProgress", "items": [] } }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/started",
                                    "params": { "threadId": "codex-arch-1", "turn": { "id": "turn-1", "status": "inProgress", "items": [] } }
                                }),
                            );
                            // Emit rateLimits, valid context usage, then missing-window + zero-last usage.
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "account/rateLimits/updated",
                                    "params": {
                                        "rateLimits": {
                                            "limitId": "codex",
                                            "planType": "pro",
                                            "primary": { "usedPercent": 80, "resetsAt": 1_900_000_000, "windowDurationMins": 300 }
                                        }
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "thread/tokenUsage/updated",
                                    "params": {
                                        "threadId": "codex-arch-1",
                                        "turnId": "turn-1",
                                        "tokenUsage": {
                                            "total": { "totalTokens": 1200, "inputTokens": 900, "outputTokens": 300 },
                                            "last": { "totalTokens": 1200, "inputTokens": 900, "outputTokens": 300 },
                                            "modelContextWindow": 200000
                                        }
                                    }
                                }),
                            );
                        } else {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "turn": { "id": "turn-2", "status": "inProgress", "items": [] } }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "thread/tokenUsage/updated",
                                    "params": {
                                        "threadId": "codex-arch-1",
                                        "turnId": "turn-2",
                                        "tokenUsage": {
                                            "total": { "totalTokens": 9500, "inputTokens": 7000, "outputTokens": 2500 },
                                            "last": { "totalTokens": 0, "inputTokens": 500, "outputTokens": 0 }
                                        }
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "error",
                                    "params": {
                                        "threadId": "codex-arch-1",
                                        "turnId": "turn-2",
                                        "willRetry": false,
                                        "error": {
                                            "message": "Usage limit reached",
                                            "codexErrorInfo": "usageLimitExceeded"
                                        }
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "account/updated",
                                    "params": {}
                                }),
                            );
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/completed",
                                    "params": { "threadId": "codex-arch-1", "turn": { "id": "turn-2", "status": "completed", "items": [] } }
                                }),
                            );
                        }
                    }
                    "turn/steer" => {
                        let s = steer_srv.fetch_add(1, Ordering::SeqCst);
                        if s == 0 {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "turn": { "id": "turn-1" } }
                                }),
                            );
                        } else {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "error": {
                                        "code": -32600,
                                        "message": "active turn not steerable",
                                        "data": { "codexErrorInfo": { "activeTurnNotSteerable": { "turnKind": "compact" } } }
                                    }
                                }),
                            );
                            // Finish turn-1 so the fallback queued prompt dispatches as turn-2.
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/completed",
                                    "params": { "threadId": "codex-arch-1", "turn": { "id": "turn-1", "status": "completed", "items": [] } }
                                }),
                            );
                        }
                    }
                    _ => {}
                }
                line.clear();
            }
        });
        Ok(CodexClient::from_io(s2c_read, c2s_write, None))
    });

    // Pre-create thread with existing archived native_session_id in SQLite.
    let (ws_id, tid) = {
        let mut db = WorkbenchDb::open(&db_path).unwrap();
        let proj = db
            .open_or_create_project(&ws.to_string_lossy(), unix_epoch_ms())
            .unwrap();
        let thr = db
            .create_thread(
                &proj.id,
                "Archived Codex",
                HarnessKind::Codex,
                None,
                None,
                Some("codex-arch-1"),
                unix_epoch_ms(),
            )
            .unwrap();
        (proj.id, thr.id)
    };

    let handle = CoreRuntime::spawn_file_with_codex_factory(
        db_path.clone(),
        CoreRuntimeConfig::default().with_control_pipe(false),
        factory,
    );
    let mut guard = EventSeqGuard::new();

    // Submit turn-one -> triggers archived resume -> auto unarchive -> retry resume -> turn-1 active.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(tid.clone()),
            content: "turn-one".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut saw_rate_limits_some = false;
    let mut saw_initial_window = false;
    let dl = Instant::now() + Duration::from_secs(8);
    while Instant::now() < dl && (!saw_rate_limits_some || !saw_initial_window) {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::CodexRateLimitsUpdated(Some(snap)) => {
                assert_eq!(snap.plan_type.as_deref(), Some("pro"));
                assert_eq!(snap.primary.as_ref().and_then(|w| w.used_percent), Some(80));
                saw_rate_limits_some = true;
            }
            CoreEvent::TurnMetricsUpdated { turn_metrics, .. } => {
                if turn_metrics.context_used_tokens == Some(1200)
                    && turn_metrics.context_window_tokens == Some(200_000)
                {
                    saw_initial_window = true;
                }
            }
            _ => {}
        }
    }
    assert!(saw_rate_limits_some);
    assert!(saw_initial_window);
    assert_eq!(unarchive_calls.load(Ordering::SeqCst), 1);
    assert_eq!(resume_calls.load(Ordering::SeqCst), 2);

    // First in-turn submit succeeds via turn/steer.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(tid.clone()),
            content: "steer-in-flight".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl {
        if let CoreEvent::ThreadStateUpdated {
            state: ThreadRunState::Running { action_summary },
            ..
        } = wait_event(&handle, &mut guard).event
            && action_summary.contains("插话")
        {
            break;
        }
    }

    // Second in-turn submit hits activeTurnNotSteerable (compact) -> falls back to queue -> runs as turn-2.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(tid.clone()),
            content: "queued-after-compact".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut saw_usage_limit_err = false;
    let mut saw_rate_limits_cleared = false;
    let mut saw_window_cleared = false;
    let mut completed_count = 0usize;
    let dl = Instant::now() + Duration::from_secs(8);
    while Instant::now() < dl && completed_count < 2 {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::Error { operation, message } if operation == "CodexUsageLimit" => {
                assert!(message.contains("额度已达上限"));
                saw_usage_limit_err = true;
            }
            CoreEvent::CodexRateLimitsUpdated(None) => {
                saw_rate_limits_cleared = true;
            }
            CoreEvent::TurnMetricsUpdated { turn_metrics, .. } => {
                if turn_metrics.context_window_tokens.is_none() {
                    // C-06: window cleared to None and context_used NEVER fell back to 9500!
                    assert_ne!(turn_metrics.context_used_tokens, Some(9500));
                    saw_window_cleared = true;
                }
            }
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } => {
                completed_count += 1;
            }
            _ => {}
        }
    }
    assert_eq!(completed_count, 2);
    assert_eq!(steer_calls.load(Ordering::SeqCst), 2);
    assert!(saw_usage_limit_err);
    assert!(saw_rate_limits_cleared);
    assert!(saw_window_cleared);
    assert_eq!(
        *turn_start_prompts.lock().unwrap(),
        vec!["turn-one".to_string(), "queued-after-compact".to_string()]
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo_093_b1_codex_auto_switch_overrides_turn_sandbox_policy_both_directions() {
    use std::io::{BufRead, BufReader, Write};

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo093-b1-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let ws = dir.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let db_path = dir.join("workbench.db");

    let recorded = Arc::new(Mutex::new(Vec::<(String, serde_json::Value)>::new()));
    let rec_c = Arc::clone(&recorded);

    let factory: CodexClientFactory = Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let rec_srv = Arc::clone(&rec_c);
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let mut turn_n = 0u32;
            let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let msg: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                let method = msg["method"].as_str().unwrap_or("").to_string();
                let id = msg.get("id").cloned();
                let params = msg["params"].clone();
                if matches!(method.as_str(), "thread/start" | "turn/start") {
                    rec_srv.lock().unwrap().push((method.clone(), params.clone()));
                }
                match method.as_str() {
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
                    "thread/start" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": {
                                "thread": { "id": "codex-b1-1" },
                                "approvalPolicy": params["approvalPolicy"],
                                "sandbox": params["sandbox"]
                            }
                        }),
                    ),
                    "turn/start" => {
                        turn_n += 1;
                        let tid = format!("turn-b1-{turn_n}");
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "turn": { "id": tid, "status": "inProgress", "items": [] } }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": "codex-b1-1",
                                    "turn": { "id": tid, "status": "completed", "items": [] }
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
        db_path,
        CoreRuntimeConfig::default().with_control_pipe(false),
        factory,
    );
    let mut guard = EventSeqGuard::new();
    handle
        .try_send(UiCommand::OpenWorkspace {
            path: ws.to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    // Turn 1: full-access
    handle
        .try_send(UiCommand::StageNewCodexThreadPermission {
            mode_id: Some(crate::model::CODEX_MODE_FULL_ACCESS.to_string()),
        })
        .unwrap();
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "turn-full".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut local_tid = None;
    let dl = Instant::now() + Duration::from_secs(8);
    while Instant::now() < dl {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => local_tid = Some(thread.id),
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } => break,
            CoreEvent::Error { operation, message } => {
                panic!("unexpected error: {operation}: {message}");
            }
            _ => {}
        }
    }
    let tid = local_tid.expect("local_tid");

    // Switch full-access -> codex-auto -> codex-ask -> codex-auto on the same attached thread.
    for (mode, prompt) in [
        (crate::model::CODEX_MODE_AUTO, "turn-auto-from-full"),
        (crate::model::CODEX_MODE_ASK, "turn-ask"),
        (crate::model::CODEX_MODE_AUTO, "turn-auto-from-ask"),
    ] {
        handle
            .try_send(UiCommand::SetThreadPermissionMode {
                thread_id: tid.clone(),
                mode_id: mode.to_string(),
            })
            .unwrap();
        let dl = Instant::now() + Duration::from_secs(5);
        while Instant::now() < dl {
            if let CoreEvent::SessionModeUpdated { thread_id, mode_id } =
                wait_event(&handle, &mut guard).event
                && thread_id == tid
            {
                assert_eq!(mode_id, mode);
                break;
            }
        }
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

    let log = recorded.lock().unwrap().clone();
    assert_eq!(log.len(), 5, "expected thread/start + 4 turn/start: {log:?}");
    assert_eq!(log[0].0, "thread/start");
    assert_eq!(
        log[1].1["sandboxPolicy"],
        serde_json::json!({ "type": "dangerFullAccess" })
    );
    // full-access -> codex-auto MUST explicitly override sandboxPolicy to workspaceWrite.
    assert_eq!(log[2].0, "turn/start");
    assert_eq!(log[2].1["approvalPolicy"], "on-request");
    assert_eq!(log[2].1["approvalsReviewer"], "auto_review");
    assert_eq!(
        log[2].1["sandboxPolicy"],
        serde_json::json!({ "type": "workspaceWrite" })
    );
    // codex-ask -> readOnly.
    assert_eq!(log[3].0, "turn/start");
    assert_eq!(
        log[3].1["sandboxPolicy"],
        serde_json::json!({ "type": "readOnly" })
    );
    // codex-ask -> codex-auto MUST explicitly override sandboxPolicy back to workspaceWrite.
    assert_eq!(log[4].0, "turn/start");
    assert_eq!(log[4].1["approvalPolicy"], "on-request");
    assert_eq!(log[4].1["approvalsReviewer"], "auto_review");
    assert_eq!(
        log[4].1["sandboxPolicy"],
        serde_json::json!({ "type": "workspaceWrite" })
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo_093_b2_staged_codex_permission_is_drained_on_failed_or_non_user_submit() {
    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo093-b2-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let ws = dir.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let db_path = dir.join("workbench.db");

    let handle = CoreRuntime::spawn_file_with_factories(
        db_path,
        CoreRuntimeConfig::default().with_control_pipe(false),
        None,
        None,
    );
    let mut guard = EventSeqGuard::new();
    handle
        .try_send(UiCommand::OpenWorkspace {
            path: ws.to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    // 1. Stage full-access, then trigger a failed new-thread submit (invalid workspace_id).
    handle
        .try_send(UiCommand::StageNewCodexThreadPermission {
            mode_id: Some(crate::model::CODEX_MODE_FULL_ACCESS.to_string()),
        })
        .unwrap();
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: "ws-does-not-exist".into(),
            thread_id: None,
            content: "will fail db insert".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let dl = Instant::now() + Duration::from_secs(5);
    let mut saw_err = false;
    while Instant::now() < dl {
        if let CoreEvent::Error { operation, .. } = wait_event(&handle, &mut guard).event
            && operation == "SubmitPrompt"
        {
            saw_err = true;
            break;
        }
    }
    assert!(saw_err, "expected SubmitPrompt failure for nonexistent workspace");

    // Subsequent normal user submit WITHOUT staging MUST NOT inherit leaked full-access.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "clean user thread after failure".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let dl = Instant::now() + Duration::from_secs(5);
    let mut clean_thread_id = String::new();
    let mut clean_perm = Some("unexpected".to_string());
    while Instant::now() < dl {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => {
                clean_thread_id = thread.id;
                clean_perm = thread.permission_mode;
                break;
            }
            CoreEvent::Error { operation, message } => {
                panic!("unexpected error creating clean user thread: {operation}: {message}");
            }
            _ => {}
        }
    }
    assert!(!clean_thread_id.is_empty());
    assert_eq!(
        clean_perm, None,
        "staged permission must be drained on failed submit with zero residue"
    );

    // 2. Stage full-access, then submit with a non-user origin (Delegation referencing a valid
    //    existing parent thread so the SQLite FK succeeds): must neither apply to the non-user
    //    thread nor leak to a subsequent user thread.
    handle
        .try_send(UiCommand::StageNewCodexThreadPermission {
            mode_id: Some(crate::model::CODEX_MODE_FULL_ACCESS.to_string()),
        })
        .unwrap();
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "non-user origin submit".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::Delegation {
                request_id: "req-b2".into(),
                parent_thread_id: clean_thread_id,
            },
            references: Vec::new(),
        })
        .unwrap();
    let dl = Instant::now() + Duration::from_secs(5);
    let mut non_user_perm = Some("unexpected".to_string());
    while Instant::now() < dl {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => {
                non_user_perm = thread.permission_mode;
                break;
            }
            CoreEvent::Error { operation, message } => {
                panic!("unexpected error on non-user submit: {operation}: {message}");
            }
            _ => {}
        }
    }
    assert_eq!(
        non_user_perm, None,
        "non-user origin must never inherit staged Codex permission"
    );

    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: None,
            content: "user thread after non-user submit".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let dl = Instant::now() + Duration::from_secs(5);
    let mut followup_perm = Some("unexpected".to_string());
    while Instant::now() < dl {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => {
                followup_perm = thread.permission_mode;
                break;
            }
            CoreEvent::Error { operation, message } => {
                panic!("unexpected error on followup user submit: {operation}: {message}");
            }
            _ => {}
        }
    }
    assert_eq!(
        followup_perm, None,
        "staged permission must not leak after non-user submit"
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo_093_b4_steer_stop_no_ghost_restart_and_non_fallback_error_keeps_turn_alive() {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::AtomicUsize;

    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-wo093-b4-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let ws = dir.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let db_path = dir.join("workbench.db");

    let turn_start_prompts = Arc::new(Mutex::new(Vec::<String>::new()));
    let steer_seen = Arc::new(AtomicUsize::new(0));
    let prompts_c = Arc::clone(&turn_start_prompts);
    let steer_c = Arc::clone(&steer_seen);

    let factory: CodexClientFactory = Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let prompts_srv = Arc::clone(&prompts_c);
        let steer_srv = Arc::clone(&steer_c);
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let mut pending_stop_steer_id: Option<serde_json::Value> = None;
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
                    "thread/start" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": { "thread": { "id": "codex-b4-1" } }
                        }),
                    ),
                    "turn/start" => {
                        let prompt = msg["params"]["input"][0]["text"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        prompts_srv.lock().unwrap().push(prompt.clone());
                        let tid = format!("turn-b4-{}", prompts_srv.lock().unwrap().len());
                        send(
                            &mut w,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "turn": { "id": tid, "status": "inProgress", "items": [] } }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "method": "turn/started",
                                "params": { "threadId": "codex-b4-1", "turn": { "id": tid, "status": "inProgress", "items": [] } }
                            }),
                        );
                    }
                    "turn/steer" => {
                        let idx = steer_srv.fetch_add(1, Ordering::SeqCst);
                        if idx == 0 {
                            // Part A: non-fallback RPC error while active turn is alive.
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "error": { "code": -32602, "message": "invalid steer payload" }
                                }),
                            );
                            // Wait briefly then finish turn-1 normally so we can assert it stayed active.
                            thread::sleep(Duration::from_millis(60));
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/completed",
                                    "params": { "threadId": "codex-b4-1", "turn": { "id": "turn-b4-1", "status": "completed", "items": [] } }
                                }),
                            );
                        } else if idx == 1 {
                            // Part B: hold steer reply until `turn/interrupt` arrives, then return
                            // fallback error (`activeTurnNotSteerable`).
                            pending_stop_steer_id = id;
                        } else {
                            // Part C: return fallback error -> enqueues deferred prompt, then fail turn-3.
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "error": {
                                        "code": -32600,
                                        "message": "active turn not steerable",
                                        "data": { "codexErrorInfo": { "activeTurnNotSteerable": { "turnKind": "compact" } } }
                                    }
                                }),
                            );
                            thread::sleep(Duration::from_millis(40));
                            send(
                                &mut w,
                                serde_json::json!({
                                    "method": "turn/completed",
                                    "params": {
                                        "threadId": "codex-b4-1",
                                        "turn": {
                                            "id": "turn-b4-3",
                                            "status": "failed",
                                            "items": [],
                                            "error": { "message": "simulated failure" }
                                        }
                                    }
                                }),
                            );
                        }
                    }
                    "turn/interrupt" => {
                        send(&mut w, serde_json::json!({ "id": id.unwrap(), "result": {} }));
                        if let Some(steer_id) = pending_stop_steer_id.take() {
                            thread::sleep(Duration::from_millis(30));
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": steer_id,
                                    "error": {
                                        "code": -32600,
                                        "message": "active turn not steerable",
                                        "data": { "codexErrorInfo": { "activeTurnNotSteerable": { "turnKind": "compact" } } }
                                    }
                                }),
                            );
                        }
                    }
                    _ => {}
                }
                line.clear();
            }
        });
        Ok(CodexClient::from_io(s2c_read, c2s_write, None))
    });

    let handle = CoreRuntime::spawn_file_with_codex_factory(
        db_path,
        CoreRuntimeConfig::default().with_control_pipe(false),
        factory,
    );
    let mut guard = EventSeqGuard::new();
    handle
        .try_send(UiCommand::OpenWorkspace {
            path: ws.to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    // Part A: Start turn-1, wait for Running, send non-fallback steer error.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "turn-1".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut tid = String::new();
    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => tid = thread.id,
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Running { .. },
                ..
            } => break,
            _ => {}
        }
    }
    assert!(!tid.is_empty());

    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(tid.clone()),
            content: "steer-non-fallback".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut saw_steer_err = false;
    let mut saw_idle_during_turn1 = false;
    let dl = Instant::now() + Duration::from_secs(8);
    while Instant::now() < dl {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::Error { operation, .. } if operation == "CodexTurnSteer" => {
                saw_steer_err = true;
            }
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Idle,
                ..
            } => {
                saw_idle_during_turn1 = true;
            }
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } => break,
            _ => {}
        }
    }
    assert!(saw_steer_err, "expected CoreEvent::Error with operation=CodexTurnSteer");
    assert!(
        !saw_idle_during_turn1,
        "non-fallback steer error MUST NOT flip an active turn to Idle"
    );

    // Part B: Start turn-2, send steer, immediately StopTurn -> delayed fallback MUST NOT ghost-restart.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(tid.clone()),
            content: "turn-2".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl {
        if matches!(
            wait_event(&handle, &mut guard).event,
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Running { .. },
                ..
            }
        ) {
            break;
        }
    }

    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(tid.clone()),
            content: "steer-before-stop".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    // Wait until mock server received the steer request before issuing StopTurn.
    let wait_steer_dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < wait_steer_dl && steer_seen.load(Ordering::SeqCst) < 2 {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(steer_seen.load(Ordering::SeqCst), 2);

    handle
        .try_send(UiCommand::StopTurn {
            thread_id: tid.clone(),
        })
        .unwrap();
    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl {
        if matches!(
            wait_event(&handle, &mut guard).event,
            CoreEvent::TurnStopped { .. }
        ) {
            break;
        }
    }
    // Give delayed steer fallback reply time to reach CoreWorker and verify no ghost turn started.
    thread::sleep(Duration::from_millis(120));
    assert_eq!(
        *turn_start_prompts.lock().unwrap(),
        vec!["turn-1".to_string(), "turn-2".to_string()],
        "delayed steer fallback after StopTurn must NEVER ghost-restart a new turn"
    );

    // Part C: Start turn-3, trigger deferred steer prompt, then fail turn-3 -> deferred prompt cleared.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(tid.clone()),
            content: "turn-3".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl {
        if matches!(
            wait_event(&handle, &mut guard).event,
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Running { .. },
                ..
            }
        ) {
            break;
        }
    }
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(tid),
            content: "steer-deferred-should-clear".into(),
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
                state: ThreadRunState::Idle,
                ..
            }
        ) {
            break;
        }
    }
    thread::sleep(Duration::from_millis(100));
    assert_eq!(
        *turn_start_prompts.lock().unwrap(),
        vec![
            "turn-1".to_string(),
            "turn-2".to_string(),
            "turn-3".to_string(),
        ],
        "Failed TurnCompleted must clear deferred Codex prompts without auto-draining them"
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
