//! End-to-end CoreRuntime verification for V3-19 (Schema v12 native thread forking across
//! Codex, Pi, and `agy`, explicit `ExcerptFallback` degradation, state/blob isolation, remote
//! refusal) and R-049 (`agy` worktree working directory inheritance).

use super::super::*;
use super::wait_event;
use crate::model::{
    FORK_DISK_DISCLAIMER, ForkMode, PayloadBlobKind, PayloadSliceRange, PendingInteractionKind,
    PendingInteractionRef, REMOTE_FORK_UNSUPPORTED_MESSAGE,
};

#[test]
fn v3_19_codex_native_fork_isolation_and_unsupported_excerpt_fallback() {
    use std::io::{BufRead, BufReader, Write};

    let dir = std::env::temp_dir().join(format!(
        "gpui-wb-v3-19-codex-fork-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-codex");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");

    let fail_fork = Arc::new(AtomicBool::new(false));
    let fail_fork_factory = Arc::clone(&fail_fork);

    let codex_factory: CodexClientFactory = Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let fail_flag = Arc::clone(&fail_fork_factory);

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
                    "model/list" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": {
                                "data": [{
                                    "id": "gpt-6-luna",
                                    "model": "gpt-6-luna",
                                    "displayName": "GPT-6-Luna",
                                    "isDefault": true,
                                    "supportedReasoningEfforts": [{ "reasoningEffort": "high" }]
                                }]
                            }
                        }),
                    ),
                    "thread/fork" => {
                        if fail_flag.load(Ordering::SeqCst) {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "error": { "code": -32601, "message": "Method not found: thread/fork" }
                                }),
                            );
                        } else {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": {
                                        "thread": { "id": "codex-forked-99" },
                                        "model": "gpt-6-luna",
                                        "cwd": "D:\\ws-codex"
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

    // Seed a source Codex thread with native_session_id, messages, pending_interaction, and a payload_blob.
    let source_tid: String;
    let source_no_sid_tid: String;
    {
        let mut db = WorkbenchDb::open(&db_path).unwrap();
        let t0 = unix_epoch_ms();
        let ws = db
            .open_or_create_project(&workspace.to_string_lossy(), t0)
            .unwrap();
        let mut src = db
            .create_thread(
                &ws.id,
                "Codex 源会话",
                HarnessKind::Codex,
                Some("gpt-6-luna"),
                Some(ThinkingLevel::High),
                Some("codex-src-1"),
                t0,
            )
            .unwrap();
        src.pending_interactions.push(PendingInteractionRef {
            id: "pending-codex-1".into(),
            kind: PendingInteractionKind::Approval,
            summary: "待审批命令".into(),
        });
        src.state = ThreadRunState::NeedsAttention;
        db.upsert_thread(&src, t0 + 1).unwrap();
        db.append_transcript_item(
            &src.id,
            &TranscriptItem::user("u-1", "请排查登录鉴权", "刚刚"),
            t0 + 2,
        )
        .unwrap();
        db.append_transcript_item(
            &src.id,
            &TranscriptItem::assistant("a-1", "已定位 auth.rs 令牌校验问题", "刚刚", false),
            t0 + 3,
        )
        .unwrap();
        db.put_payload_blob(
            "tool-out-1",
            &src.id,
            PayloadBlobKind::CommandOutput,
            "SOURCE_CODEX_BLOB_PAYLOAD",
            t0 + 4,
        )
        .unwrap();
        source_tid = src.id;

        let no_sid = db
            .create_thread(
                &ws.id,
                "无原生ID的Codex会话",
                HarnessKind::Codex,
                Some("gpt-6-luna"),
                Some(ThinkingLevel::High),
                None,
                t0 + 5,
            )
            .unwrap();
        db.append_transcript_item(
            &no_sid.id,
            &TranscriptItem::user("u-ns-1", "本地草稿消息", "刚刚"),
            t0 + 6,
        )
        .unwrap();
        source_no_sid_tid = no_sid.id;
    }

    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        Some(codex_factory),
        None,
        None,
    );
    let mut guard = EventSeqGuard::new();

    // 1. Native Codex `thread/fork` succeeds with full isolation.
    handle
        .try_send(UiCommand::ForkThread {
            source_thread_id: source_tid.clone(),
            fork_from_item_seq: None,
            fork_from_item_id: Some("a-1".into()),
            remote_host_id: None,
        })
        .unwrap();
    let (native_fork_tid, native_info) = loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadForked {
                thread,
                fork_info,
                excerpt_draft_text,
                ..
            } => {
                assert_eq!(thread.native_session_id.as_deref(), Some("codex-forked-99"));
                assert!(thread.parent_thread_id.is_none());
                assert!(thread.delegation_request_id.is_none());
                assert!(thread.pending_interactions.is_empty());
                assert!(thread.transcript.is_empty());
                assert_eq!(thread.total_transcript_items, 0);
                assert!(excerpt_draft_text.is_none());
                break (thread.id, fork_info);
            }
            CoreEvent::Error { operation, message } => {
                panic!("unexpected error in {operation}: {message}");
            }
            _ => continue,
        }
    };
    assert_eq!(native_info.fork_mode, ForkMode::Native);
    assert_eq!(native_info.forked_from_thread_id.as_deref(), Some(source_tid.as_str()));
    assert_eq!(native_info.forked_from_item_seq, Some(2));
    assert_eq!(native_info.forked_from_title, "Codex 源会话");

    // 2. When Codex returns `-32601 Method not found`, gracefully degrade to `ExcerptFallback`.
    fail_fork.store(true, Ordering::SeqCst);
    handle
        .try_send(UiCommand::ForkThread {
            source_thread_id: source_tid.clone(),
            fork_from_item_seq: Some(2),
            fork_from_item_id: None,
            remote_host_id: None,
        })
        .unwrap();
    loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadForked {
                thread,
                fork_info,
                excerpt_draft_text,
                ..
            } => {
                assert_eq!(fork_info.fork_mode, ForkMode::ExcerptFallback);
                assert!(thread.native_session_id.is_none());
                assert!(thread.parent_thread_id.is_none());
                let draft = excerpt_draft_text.expect("fallback must prefill excerpt draft");
                assert!(draft.contains("摘录新建"));
                assert!(draft.contains("auth.rs 令牌校验问题"));
                assert!(draft.contains(FORK_DISK_DISCLAIMER));
                break;
            }
            CoreEvent::Error { operation, message } => {
                panic!("unexpected error in {operation}: {message}");
            }
            _ => continue,
        }
    }

    // 3. Source thread without `native_session_id` also degrades explicitly to `ExcerptFallback`.
    handle
        .try_send(UiCommand::ForkThread {
            source_thread_id: source_no_sid_tid.clone(),
            fork_from_item_seq: None,
            fork_from_item_id: None,
            remote_host_id: None,
        })
        .unwrap();
    loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadForked {
                fork_info,
                excerpt_draft_text,
                ..
            } => {
                assert_eq!(fork_info.fork_mode, ForkMode::ExcerptFallback);
                assert!(excerpt_draft_text.unwrap().contains("本地草稿消息"));
                break;
            }
            _ => continue,
        }
    }

    handle.shutdown();

    // Verify source payload_blobs and messages remain untouched in SQLite.
    let db = WorkbenchDb::open(&db_path).unwrap();
    let src_blob = db
        .read_payload_slice(
            &source_tid,
            "tool-out-1",
            PayloadSliceRange::Bytes { offset: 0, limit: 128 },
        )
        .unwrap()
        .unwrap();
    assert_eq!(src_blob.content, "SOURCE_CODEX_BLOB_PAYLOAD");
    assert_eq!(db.get_latest_transcript_seq(&native_fork_tid).unwrap(), None);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v3_19_pi_native_clone_preserves_source_jsonl_and_degrades_cleanly() {
    use std::io::{BufRead, BufReader, Write};

    let dir = std::env::temp_dir().join(format!(
        "gpui-wb-v3-19-pi-fork-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-pi");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");

    // Create a genuine Pi JSONL v3 source session file and snapshot its exact bytes.
    let source_jsonl = dir.join("pi-source-1.jsonl");
    let cloned_jsonl = dir.join("pi-cloned-2.jsonl");
    let source_jsonl_content = format!(
        "{{\"type\":\"session\",\"version\":3,\"id\":\"pi-src-sid-1\",\"timestamp\":\"2026-12-16T00:00:00Z\",\"cwd\":{}}}\n{{\"type\":\"message\",\"id\":\"e1\",\"parentId\":null,\"timestamp\":\"2026-12-16T00:00:01Z\",\"message\":{{\"role\":\"user\",\"content\":\"hello pi\"}}}}\n",
        serde_json::to_string(&workspace.to_string_lossy().to_string()).unwrap()
    );
    std::fs::write(&source_jsonl, &source_jsonl_content).unwrap();

    let reject_clone = Arc::new(AtomicBool::new(false));
    let reject_flag_factory = Arc::clone(&reject_clone);
    let cloned_jsonl_for_factory = cloned_jsonl.clone();
    let workspace_for_factory = workspace.clone();

    let pi_factory: PiClientFactory = Arc::new(move |_req: &PiSessionLaunchRequest| {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let reject = Arc::clone(&reject_flag_factory);
        let cloned_path = cloned_jsonl_for_factory.clone();
        let ws_path = workspace_for_factory.clone();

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
                let id = msg["id"].as_str().unwrap_or("").to_string();
                let cmd = msg["type"].as_str().unwrap_or("");
                match cmd {
                    "clone" => {
                        if reject.load(Ordering::SeqCst) {
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id,
                                    "type": "response",
                                    "command": "clone",
                                    "success": false,
                                    "error": "Unknown command: clone"
                                }),
                            );
                        } else {
                            let new_hdr = format!(
                                "{{\"type\":\"session\",\"version\":3,\"id\":\"pi-cloned-sid-2\",\"timestamp\":\"2026-12-16T00:05:00Z\",\"cwd\":{}}}\n",
                                serde_json::to_string(&ws_path.to_string_lossy().to_string()).unwrap()
                            );
                            let _ = std::fs::write(&cloned_path, new_hdr);
                            send(
                                &mut w,
                                serde_json::json!({
                                    "id": id,
                                    "type": "response",
                                    "command": "clone",
                                    "success": true,
                                    "data": { "cancelled": false }
                                }),
                            );
                        }
                    }
                    "get_state" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id,
                            "type": "response",
                            "command": "get_state",
                            "success": true,
                            "data": {
                                "sessionId": "pi-cloned-sid-2",
                                "sessionFile": cloned_path.to_string_lossy().to_string(),
                                "isStreaming": false,
                                "isCompacting": false
                            }
                        }),
                    ),
                    _ => {}
                }
                line.clear();
            }
        });

        Ok(PiClient::from_io(s2c_read, c2s_write))
    });

    let source_tid: String;
    {
        let mut db = WorkbenchDb::open(&db_path).unwrap();
        let t0 = unix_epoch_ms();
        let ws = db
            .open_or_create_project(&workspace.to_string_lossy(), t0)
            .unwrap();
        let src = db
            .create_thread(
                &ws.id,
                "Pi 源会话",
                HarnessKind::Pi,
                None,
                None,
                Some("pi-src-sid-1"),
                t0,
            )
            .unwrap();
        db.update_thread_native_session_file(&src.id, Some(&source_jsonl.to_string_lossy()), t0 + 1)
            .unwrap();
        db.append_transcript_item(
            &src.id,
            &TranscriptItem::user("pi-u1", "优化索引查询", "刚刚"),
            t0 + 2,
        )
        .unwrap();
        source_tid = src.id;
    }

    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        None,
        Some(pi_factory),
        None,
    );
    let mut guard = EventSeqGuard::new();

    // 1. Native Pi clone succeeds and binds the brand-new sessionFile without touching original JSONL.
    handle
        .try_send(UiCommand::ForkThread {
            source_thread_id: source_tid.clone(),
            fork_from_item_seq: None,
            fork_from_item_id: None,
            remote_host_id: None,
        })
        .unwrap();
    let forked_tid = loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadForked {
                thread,
                fork_info,
                excerpt_draft_text,
                ..
            } => {
                assert_eq!(fork_info.fork_mode, ForkMode::Native);
                assert_eq!(thread.native_session_id.as_deref(), Some("pi-cloned-sid-2"));
                assert!(thread.parent_thread_id.is_none());
                assert!(excerpt_draft_text.is_none());
                break thread.id;
            }
            CoreEvent::Error { operation, message } => {
                panic!("unexpected error in {operation}: {message}");
            }
            _ => continue,
        }
    };

    // Original JSONL file MUST be byte-for-byte unchanged!
    assert_eq!(
        std::fs::read_to_string(&source_jsonl).unwrap(),
        source_jsonl_content
    );

    // 2. When Pi rejects `clone` with `Unknown command`, degrade explicitly to `ExcerptFallback`.
    reject_clone.store(true, Ordering::SeqCst);
    handle
        .try_send(UiCommand::ForkThread {
            source_thread_id: source_tid.clone(),
            fork_from_item_seq: None,
            fork_from_item_id: None,
            remote_host_id: None,
        })
        .unwrap();
    loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadForked {
                thread,
                fork_info,
                excerpt_draft_text,
                ..
            } => {
                assert_eq!(fork_info.fork_mode, ForkMode::ExcerptFallback);
                assert!(thread.native_session_id.is_none());
                assert!(excerpt_draft_text.unwrap().contains("优化索引查询"));
                break;
            }
            _ => continue,
        }
    }

    handle.shutdown();

    let db = WorkbenchDb::open(&db_path).unwrap();
    assert_eq!(
        db.get_thread_native_session_file(&forked_tid).unwrap().as_deref(),
        Some(cloned_jsonl.to_string_lossy().as_ref())
    );
    assert_eq!(
        db.get_thread_native_session_file(&source_tid).unwrap().as_deref(),
        Some(source_jsonl.to_string_lossy().as_ref())
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v3_19_agy_persists_message_id_forks_with_message_id_and_degrades_when_unsupported() {
    use std::io::{BufRead, BufReader, Write};

    let dir = std::env::temp_dir().join(format!(
        "gpui-wb-v3-19-agy-fork-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let workspace = dir.join("ws-agy");
    std::fs::create_dir_all(&workspace).unwrap();
    let db_path = dir.join("workbench.db");

    let seen_fork_calls = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let advertise_fork_false = Arc::new(AtomicBool::new(false));
    let seen_factory = Arc::clone(&seen_fork_calls);
    let cap_false_factory = Arc::clone(&advertise_fork_false);

    let agy_factory: AgyClientFactory = Arc::new(move |_req: &AgySessionLaunchRequest| {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let seen = Arc::clone(&seen_factory);
        let cap_false = Arc::clone(&cap_false_factory);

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
                        let fork_cap = if cap_false.load(Ordering::SeqCst) {
                            serde_json::Value::Bool(false)
                        } else {
                            serde_json::json!({})
                        };
                        send(
                            &mut w,
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "protocolVersion": 1,
                                    "agentInfo": { "name": "agy-mock", "version": "1.6.0" },
                                    "agentCapabilities": {
                                        "loadSession": true,
                                        "sessionCapabilities": { "fork": fork_cap }
                                    }
                                }
                            }),
                        );
                    }
                    "session/new" => send(
                        &mut w,
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "sessionId": "agy-src-sid-10",
                                "models": {
                                    "currentModelId": "gemini-4-neon",
                                    "availableModels": [{ "modelId": "gemini-4-neon", "name": "Gemini 4 Neon" }]
                                },
                                "configOptions": [{
                                    "id": "model",
                                    "name": "Model",
                                    "category": "model",
                                    "type": "select",
                                    "currentValue": "gemini-4-neon",
                                    "options": [{ "value": "gemini-4-neon", "name": "Gemini 4 Neon" }]
                                }]
                            }
                        }),
                    ),
                    "session/prompt" => {
                        send(
                            &mut w,
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": "agy-src-sid-10",
                                    "update": {
                                        "sessionUpdate": "agent_message_chunk",
                                        "messageId": "agy-acp-msg-42",
                                        "content": { "type": "text", "text": "已排查完成，建议新建分叉验证重构方案" }
                                    }
                                }
                            }),
                        );
                        send(
                            &mut w,
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "stopReason": "end_turn",
                                    "messageId": "agy-acp-msg-42"
                                }
                            }),
                        );
                    }
                    "session/fork" => {
                        seen.lock().unwrap().push(msg["params"].clone());
                        send(
                            &mut w,
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": "agy-forked-sid-77",
                                    "models": { "currentModelId": "gemini-4-neon", "availableModels": [] }
                                }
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
        db_path.clone(),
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
    let ws_id = match wait_event(&handle, &mut guard).event {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        other => panic!("expected WorkspaceOpened, got {other:?}"),
    };

    // 1. Run one full agy prompt turn so `native_message_id` (`agy-acp-msg-42`) is persisted in SQLite.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: None,
            content: "先分析重构方案".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut source_tid = String::new();
    let mut assistant_item_id = String::new();
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => {
                source_tid = thread.id;
            }
            CoreEvent::TranscriptItemUpserted { item, .. } => {
                if matches!(
                    item.item,
                    TranscriptItem::AssistantMessage {
                        is_streaming: false,
                        ..
                    }
                ) {
                    assistant_item_id = item.item.id().to_string();
                }
            }
            CoreEvent::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                ..
            } if !assistant_item_id.is_empty() => break,
            CoreEvent::Error { operation, message } => {
                panic!("unexpected error during agy prompt turn: {operation}: {message}");
            }
            _ => {}
        }
    }
    assert!(!source_tid.is_empty());
    assert!(!assistant_item_id.is_empty());

    // 2. Native agy `session/fork` sends persisted `messageId == "agy-acp-msg-42"`.
    handle
        .try_send(UiCommand::ForkThread {
            source_thread_id: source_tid.clone(),
            fork_from_item_seq: None,
            fork_from_item_id: Some(assistant_item_id.clone()),
            remote_host_id: None,
        })
        .unwrap();
    loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadForked {
                thread,
                fork_info,
                excerpt_draft_text,
                ..
            } => {
                assert_eq!(fork_info.fork_mode, ForkMode::Native);
                assert_eq!(thread.native_session_id.as_deref(), Some("agy-forked-sid-77"));
                assert!(thread.parent_thread_id.is_none());
                assert!(excerpt_draft_text.is_none());
                break;
            }
            CoreEvent::Error { operation, message } => {
                panic!("unexpected error in {operation}: {message}");
            }
            _ => continue,
        }
    }

    let fork_calls = seen_fork_calls.lock().unwrap().clone();
    assert_eq!(fork_calls.len(), 1);
    assert_eq!(fork_calls[0]["sessionId"], "agy-src-sid-10");
    assert_eq!(fork_calls[0]["messageId"], "agy-acp-msg-42");

    // 3. When agy advertises `fork: false`, gracefully degrade to `ExcerptFallback`.
    advertise_fork_false.store(true, Ordering::SeqCst);
    handle
        .try_send(UiCommand::ForkThread {
            source_thread_id: source_tid.clone(),
            fork_from_item_seq: None,
            fork_from_item_id: None,
            remote_host_id: None,
        })
        .unwrap();
    loop {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadForked {
                thread,
                fork_info,
                excerpt_draft_text,
                ..
            } => {
                assert_eq!(fork_info.fork_mode, ForkMode::ExcerptFallback);
                assert!(thread.native_session_id.is_none());
                let draft = excerpt_draft_text.expect("degraded draft");
                assert!(draft.contains("摘录新建"));
                assert!(draft.contains("建议新建分叉验证重构方案"));
                assert!(draft.contains(FORK_DISK_DISCLAIMER));
                break;
            }
            _ => continue,
        }
    }

    handle.shutdown();

    let db = WorkbenchDb::open(&db_path).unwrap();
    assert_eq!(
        db.get_transcript_item_native_message_id(&source_tid, None)
            .unwrap()
            .as_deref(),
        Some("agy-acp-msg-42")
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v3_19_remote_thread_fork_is_explicitly_rejected_without_local_spoofing() {
    let dir = std::env::temp_dir().join(format!(
        "gpui-wb-v3-19-remote-reject-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    std::fs::create_dir_all(&dir).unwrap();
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
        .try_send(UiCommand::ForkThread {
            source_thread_id: "remote-thr-99".into(),
            fork_from_item_seq: None,
            fork_from_item_id: None,
            remote_host_id: Some("peer-host-alpha".into()),
        })
        .unwrap();

    match wait_event(&handle, &mut guard).event {
        CoreEvent::Error { operation, message } => {
            assert_eq!(operation, "ForkThread");
            assert_eq!(message, REMOTE_FORK_UNSUPPORTED_MESSAGE);
        }
        other => panic!("expected CoreEvent::Error rejecting remote fork, got {other:?}"),
    }

    handle.shutdown();

    let db = WorkbenchDb::open(&db_path).unwrap();
    assert!(db.list_thread_forks().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r_049_agy_worktree_thread_inherits_worktree_cwd_and_normal_thread_uses_project_path() {
    use std::io::{BufRead, BufReader, Write};

    let dir = std::env::temp_dir().join(format!(
        "gpui-wb-r049-agy-wt-cwd-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let project_dir = dir.join("main-repo");
    let worktree_dir = dir.join("wt-feature-x");
    std::fs::create_dir_all(&project_dir).unwrap();
    std::fs::create_dir_all(&worktree_dir).unwrap();
    let db_path = dir.join("workbench.db");

    let observed_cwds = Arc::new(Mutex::new(Vec::<(String, Option<PathBuf>)>::new()));
    let observed_session_new_cwds = Arc::new(Mutex::new(Vec::<String>::new()));
    let cwds_factory = Arc::clone(&observed_cwds);
    let rpc_cwds_factory = Arc::clone(&observed_session_new_cwds);

    let agy_factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        cwds_factory
            .lock()
            .unwrap()
            .push((req.local_thread_id.clone(), req.cwd.clone()));
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let rpc_cwds = Arc::clone(&rpc_cwds_factory);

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
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "agy-mock", "version": "1.6.0" },
                                "agentCapabilities": { "loadSession": true }
                            }
                        }),
                    ),
                    "session/new" => {
                        if let Some(c) = msg["params"]["cwd"].as_str() {
                            rpc_cwds.lock().unwrap().push(c.to_string());
                        }
                        send(
                            &mut w,
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": format!("agy-sid-{}", rpc_cwds.lock().unwrap().len()),
                                    "models": {
                                        "currentModelId": "gemini-4-neon",
                                        "availableModels": [{ "modelId": "gemini-4-neon", "name": "Gemini 4 Neon" }]
                                    },
                                    "configOptions": [{
                                        "id": "model",
                                        "name": "Model",
                                        "category": "model",
                                        "type": "select",
                                        "currentValue": "gemini-4-neon",
                                        "options": [{ "value": "gemini-4-neon", "name": "Gemini 4 Neon" }]
                                    }]
                                }
                            }),
                        );
                    }
                    "session/prompt" => {
                        send(
                            &mut w,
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

    let ws_id: String;
    let wt_tid: String;
    let normal_tid: String;
    {
        let mut db = WorkbenchDb::open(&db_path).unwrap();
        let t0 = unix_epoch_ms();
        let ws = db
            .open_or_create_project(&project_dir.to_string_lossy(), t0)
            .unwrap();
        ws_id = ws.id.clone();

        let t_wt = db
            .create_thread(&ws.id, "agy worktree 子会话", HarnessKind::Agy, None, None, None, t0 + 1)
            .unwrap();
        db.set_thread_worktree(
            &t_wt.id,
            &worktree_dir.to_string_lossy(),
            "feat/r049",
            Some("main"),
            t0 + 2,
        )
        .unwrap();
        wt_tid = t_wt.id;

        let t_norm = db
            .create_thread(&ws.id, "agy 普通会话", HarnessKind::Agy, None, None, None, t0 + 3)
            .unwrap();
        normal_tid = t_norm.id;
    }

    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        None,
        None,
        Some(agy_factory),
    );
    let mut guard = EventSeqGuard::new();

    for (tid, prompt) in [(wt_tid.clone(), "run in worktree"), (normal_tid.clone(), "run in main")] {
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: Some(tid.clone()),
                content: prompt.into(),
                harness: HarnessKind::Agy,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::ThreadStateUpdated {
                    thread_id,
                    state: ThreadRunState::Completed,
                    ..
                } if thread_id == tid => break,
                CoreEvent::Error { operation, message } => {
                    panic!("unexpected error during r049 agy prompt: {operation}: {message}");
                }
                _ => {}
            }
        }
    }

    handle.shutdown();

    let seen = observed_cwds.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].0, wt_tid);
    assert_eq!(seen[0].1.as_deref(), Some(worktree_dir.as_path()));
    assert_eq!(seen[1].0, normal_tid);
    assert_eq!(seen[1].1.as_deref(), Some(project_dir.as_path()));

    let rpc_cwds = observed_session_new_cwds.lock().unwrap().clone();
    assert_eq!(rpc_cwds[0], worktree_dir.to_string_lossy());
    assert_eq!(rpc_cwds[1], project_dir.to_string_lossy());

    let _ = std::fs::remove_dir_all(&dir);
}
