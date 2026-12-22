//! End-to-end integration tests for M4 closing (`M4-09` & `M4-10`):
//! - Lightweight short-label + canonical URI (`thread://<id>`, `thread://<host>/<id>`) prompt
//!   injection without inlining full transcript history or fabricating turn counts
//! - Complete `thread read` dual views (`result` byte-bounded & `messages` `item_seq` cursor +
//!   strict byte budget) + offline/manual bounded excerpt extraction
//! - Three-Harness (Codex `dynamicTools`, Pi `workbench-cli.exe` + Named Pipe, agy
//!   `workbench-cli.exe` + Named Pipe) background delegation (`SubmitOrigin::Delegation`, zero
//!   focus steal & zero draft clearing), concurrent cross-process `thread read`, and durable
//!   `delegation_requests` transitions (`Registered -> Dispatching -> Accepted -> Succeeded`)
//! - Deterministic Pi JSONL v3 cold-resume + post-resume delegation test, plus `#[ignore]` live
//!   local `pi` CLI probe via `discover_pi_binary` / `WORKBENCH_PI_PATH`.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use workbench_core::command::{
    AgyClientFactory, AgySessionLaunchRequest, CodexClientFactory, CoreEvent, CoreHandle,
    CoreRuntime, CoreRuntimeConfig, EventSeqGuard, PiClientFactory, PiSessionLaunchRequest,
    UiCommand,
};
use workbench_core::control::{
    ENV_SB_CONTROL_PIPE, ENV_SB_SESSION_TOKEN, ENV_WORKBENCH_CONTROL_PIPE,
    ENV_WORKBENCH_SESSION_TOKEN, discover_workbench_cli_binary,
};
use workbench_core::delegation::{
    DEFAULT_THREAD_READ_MESSAGES_MAX_BYTES, DEFAULT_THREAD_READ_RESULT_MAX_BYTES,
    DelegationListFilter, DelegationPhase, MAX_THREAD_READ_RESULT_MAX_BYTES,
    NativeAcceptanceEvidence, VerifiedToolCaller, execute_dynamic_tool_call,
    format_prompt_with_thread_references, parse_thread_reference_target,
};
use workbench_core::harness::agy::AgyClient;
use workbench_core::harness::codex::{
    CodexClient, CodexDynamicToolCallResponse, CodexDynamicToolOutputItem,
};
use workbench_core::harness::pi::{
    PiClient, PiLaunchConfig, inspect_pi_session_file, read_pi_session_header,
};
use workbench_core::lifecycle::ReclaimPhase;
use workbench_core::model::{
    ApprovalDetail, ApprovalTargetKind, HarnessKind, InteractionCard, InteractionPayload,
    PayloadBlobKind, SubmitOrigin, ThinkingLevel, ThreadReference, ThreadRunState, ToolCallRecord,
    ToolPayload, ToolStatus, TranscriptItem, append_excerpt_to_draft_text,
    format_manual_thread_excerpt_block,
};
use workbench_core::process::{ENV_SB_PARENT_PID, ENV_WORKBENCH_PARENT_PID, discover_pi_binary};
use workbench_core::store::{WorkbenchDb, unix_epoch_ms};
use workbench_core::theme::ToolCategory;

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);
static CLI_BIN_PATH: OnceLock<PathBuf> = OnceLock::new();

fn temp_test_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-{tag}-{}-{seq}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

fn resolve_workbench_cli_bin() -> PathBuf {
    CLI_BIN_PATH
        .get_or_init(|| {
            if let Some(found) = discover_workbench_cli_binary() {
                return found;
            }
            let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            let workspace_root = manifest_dir
                .parent()
                .and_then(Path::parent)
                .expect("workspace root");
            let status = Command::new("cargo")
                .args(["build", "--bin", "sb-cli"])
                .current_dir(workspace_root)
                .status()
                .expect("build sb-cli binary");
            assert!(status.success(), "cargo build --bin sb-cli failed");
            let candidate = workspace_root
                .join("target")
                .join("debug")
                .join(if cfg!(windows) {
                    "sb-cli.exe"
                } else {
                    "sb-cli"
                });
            assert!(
                candidate.is_file(),
                "expected built sb-cli binary at {}",
                candidate.display()
            );
            candidate
        })
        .clone()
}

fn run_workbench_cli(pipe_name: &str, token: &str, args: &[&str]) -> (i32, Value, String) {
    let bin = resolve_workbench_cli_bin();
    let output = Command::new(bin)
        .args(args)
        .env(ENV_SB_CONTROL_PIPE, pipe_name)
        .env(ENV_SB_SESSION_TOKEN, token)
        .env_remove(ENV_SB_PARENT_PID)
        .env_remove(ENV_WORKBENCH_CONTROL_PIPE)
        .env_remove(ENV_WORKBENCH_SESSION_TOKEN)
        .env_remove(ENV_WORKBENCH_PARENT_PID)
        .output()
        .expect("spawn sb-cli.exe");
    let code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let parsed: Value = serde_json::from_str(&stdout).unwrap_or_else(|err| {
        panic!(
            "sb-cli stdout was not valid JSON (exit={code}): {err}\nstdout={stdout}\nstderr={stderr}"
        )
    });
    (code, parsed, stderr)
}

fn env_lookup(env: &[(String, String)], key: &str) -> Option<String> {
    env.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.clone())
}

fn write_json_line(w: &mut std::io::PipeWriter, val: Value) {
    let s = serde_json::to_string(&val).expect("serialize JSON line");
    let _ = w.write_all(s.as_bytes());
    let _ = w.write_all(b"\n");
    let _ = w.flush();
}

fn wait_for_event<F>(
    handle: &CoreHandle,
    guard: &mut EventSeqGuard,
    timeout: Duration,
    mut pred: F,
) -> CoreEvent
where
    F: FnMut(&CoreEvent) -> bool,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(ev) = handle.recv_event_timeout(Duration::from_millis(50)) {
            assert!(guard.accept_seq(ev.seq), "out-of-order seq {}", ev.seq);
            if pred(&ev.event) {
                return ev.event;
            }
        }
    }
    panic!("timed out waiting for expected CoreEvent after {timeout:?}");
}

fn parse_tool_json(resp: &CodexDynamicToolCallResponse) -> Value {
    match resp.content_items.first() {
        Some(CodexDynamicToolOutputItem::InputText { text }) => {
            serde_json::from_str(text).expect("valid JSON tool response")
        }
        None => panic!("tool response missing content item"),
    }
}

fn write_valid_pi_jsonl_v3(path: &Path, session_id: &str, cwd: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create pi session dir");
    }
    let header = json!({
        "type": "session",
        "version": 3,
        "id": session_id,
        "timestamp": "2026-12-15T00:00:00Z",
        "cwd": cwd,
    });
    std::fs::write(path, format!("{header}\n")).expect("write pi jsonl v3 header");
}

#[test]
fn m4_09_prompt_uri_injection_thread_read_pagination_and_manual_excerpt_e2e() {
    let dir = temp_test_dir("m4-09-read-inject");
    let db_path = dir.join("workbench.sqlite");
    let now = unix_epoch_ms();

    // 1. Seed a rich reference thread containing user/assistant turns, tool calls, interaction
    //    cards, oversized payload blobs, and a streaming draft that MUST be excluded.
    let (ws_id, ref_tid, seqs_expected) = {
        let mut db = WorkbenchDb::open(&db_path).expect("open db");
        let ws = db
            .open_or_create_project(r"D:\m4-09-workspace", now)
            .expect("create project");
        let ref_thr = db
            .create_thread(
                &ws.id,
                "这是一个非常非常非常非常非常长需要截断的参考会话标题\n带换行",
                HarnessKind::Codex,
                None,
                None,
                None,
                now,
            )
            .expect("create ref thread");

        let s1 = db
            .append_transcript_item(
                &ref_thr.id,
                &TranscriptItem::user("u1", "第一轮问题：请检查构建脚本。", "10:00"),
                now + 1,
            )
            .unwrap();
        let _tool_seq = db
            .append_transcript_item(
                &ref_thr.id,
                &TranscriptItem::tool_call(ToolCallRecord {
                    id: "tool-secret-1".into(),
                    category: ToolCategory::Exec,
                    tool_name: "bash".into(),
                    summary: "cargo test".into(),
                    status: ToolStatus::Succeeded,
                    line_count: Some(500),
                    duration_ms: Some(120),
                    payload: ToolPayload::Command {
                        command: "cargo test".into(),
                        cwd: Some(r"D:\m4-09-workspace".into()),
                        exit_code: Some(0),
                        output: "TOOL_OUTPUT_MUST_NOT_LEAK_INTO_THREAD_READ".into(),
                    },
                    expanded: false,
                }),
                now + 2,
            )
            .unwrap();
        db.put_payload_blob(
            "tool-secret-1",
            &ref_thr.id,
            PayloadBlobKind::CommandOutput,
            "HUGE_BLOB_PAYLOAD_MUST_NOT_LEAK",
            now + 2,
        )
        .unwrap();
        let _approval_seq = db
            .append_transcript_item(
                &ref_thr.id,
                &TranscriptItem::Interaction {
                    item_id: "appr-item-1".into(),
                    card: InteractionCard {
                        id: "appr-1".into(),
                        related_tool_id: Some("tool-secret-1".into()),
                        title: "审批卡必须排除".into(),
                        summary: "APPROVAL_MUST_NOT_LEAK".into(),
                        payload: InteractionPayload::Approval(ApprovalDetail {
                            target: ApprovalTargetKind::Command,
                            command: Some("rm -rf /tmp/x".into()),
                            cwd: Some(r"D:\m4-09-workspace".into()),
                            diff_files: Vec::new(),
                            reason: Some("run rm".into()),
                        }),
                        resolution: None,
                    },
                },
                now + 3,
            )
            .unwrap();
        let s2 = db
            .append_transcript_item(
                &ref_thr.id,
                &TranscriptItem::assistant("a1", "第一轮结论：所有构建脚本均已就绪。", "10:01", false),
                now + 4,
            )
            .unwrap();
        let s3 = db
            .append_transcript_item(
                &ref_thr.id,
                &TranscriptItem::user("u2", "第二轮问题：请输出中文长总结用于测试字节上限。", "10:02"),
                now + 5,
            )
            .unwrap();
        let long_cn = format!(
            "最终总结开始：{}",
            "中文多字节安全截断验证段落。".repeat(80)
        );
        let s4 = db
            .append_transcript_item(
                &ref_thr.id,
                &TranscriptItem::assistant("a2", long_cn, "10:03", false),
                now + 6,
            )
            .unwrap();
        // Streaming assistant message MUST NOT be returned by `result` or `messages`.
        let _streaming_seq = db
            .append_transcript_item(
                &ref_thr.id,
                &TranscriptItem::assistant(
                    "a-stream",
                    "STREAMING_DRAFT_MUST_BE_EXCLUDED",
                    "10:04",
                    true,
                ),
                now + 7,
            )
            .unwrap();

        // Direct unit verification of `thread_read` via unified tool dispatcher (both raw ID and `thread://` URI).
        let caller = VerifiedToolCaller::for_codex("caller-1", "native-caller-1", &ws.id);

        // A. `result` view via `thread://<id>` URI + strict byte budget + UTF-8 safety.
        let res_resp = execute_dynamic_tool_call(
            &mut db,
            &caller,
            "thread_read",
            &json!({
                "thread_id": format!("thread://{}", ref_thr.id),
                "view": "result",
                "max_bytes": 120
            }),
            now + 10,
        );
        assert!(res_resp.success);
        let res_json = parse_tool_json(&res_resp);
        assert_eq!(res_json["view"], json!("result"));
        assert_eq!(res_json["uri"], json!(format!("thread://{}", ref_thr.id)));
        assert_eq!(res_json["result"]["item_seq"], json!(s4));
        assert_eq!(res_json["result"]["truncated"], json!(true));
        let snippet = res_json["result"]["content"].as_str().unwrap();
        assert!(snippet.len() <= 120);
        assert_eq!(res_json["result"]["byte_len"], json!(snippet.len()));
        assert!(snippet.starts_with("最终总结开始："));
        assert!(res_json.get("total_turns").is_none());

        // B. Oversized `max_bytes` is strictly clamped to <= 32 KiB.
        let clamp_resp = execute_dynamic_tool_call(
            &mut db,
            &caller,
            "thread_read",
            &json!({
                "thread_id": ref_thr.id,
                "view": "result",
                "max_bytes": 999_999
            }),
            now + 11,
        );
        assert!(clamp_resp.success);
        let clamp_json = parse_tool_json(&clamp_resp);
        assert_eq!(
            clamp_json["max_bytes"],
            json!(MAX_THREAD_READ_RESULT_MAX_BYTES)
        );
        assert_eq!(DEFAULT_THREAD_READ_RESULT_MAX_BYTES, 16 * 1024);
        assert_eq!(DEFAULT_THREAD_READ_MESSAGES_MAX_BYTES, 32 * 1024);

        // C. `messages` view: `item_seq` cursor pagination (`before_seq`) + strict byte budget + no leaks.
        let page1_resp = execute_dynamic_tool_call(
            &mut db,
            &caller,
            "thread_read",
            &json!({
                "thread_id": format!("thread://{}", ref_thr.id),
                "view": "messages",
                "limit": 2,
                "max_bytes": 200
            }),
            now + 12,
        );
        assert!(page1_resp.success);
        let page1 = parse_tool_json(&page1_resp);
        assert_eq!(page1["view"], json!("messages"));
        assert!(page1["total_bytes"].as_u64().unwrap() <= 200);
        assert_eq!(page1["has_more"], json!(true));
        assert!(page1.get("total_turns").is_none());
        let next_before = page1["next_before_seq"]
            .as_i64()
            .expect("page1 must provide next_before_seq");
        assert_eq!(next_before, s4);

        // Page upward using `before_seq = next_before_seq`.
        let page2_resp = execute_dynamic_tool_call(
            &mut db,
            &caller,
            "thread_read",
            &json!({
                "thread_id": ref_thr.id,
                "view": "messages",
                "before_seq": next_before,
                "limit": 10,
                "max_bytes": 16_384
            }),
            now + 13,
        );
        assert!(page2_resp.success);
        let page2 = parse_tool_json(&page2_resp);
        let page2_seqs: Vec<i64> = page2["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["item_seq"].as_i64().unwrap())
            .collect();
        assert_eq!(page2_seqs, vec![s1, s2, s3]);
        assert_eq!(page2["has_more"], json!(false));
        assert!(page2["next_before_seq"].is_null());
        let page2_dump = page2.to_string();
        assert!(!page2_dump.contains("TOOL_OUTPUT_MUST_NOT_LEAK"));
        assert!(!page2_dump.contains("HUGE_BLOB_PAYLOAD"));
        assert!(!page2_dump.contains("APPROVAL_MUST_NOT_LEAK"));
        assert!(!page2_dump.contains("STREAMING_DRAFT_MUST_BE_EXCLUDED"));

        // D. Forward incremental pagination via `after_seq`.
        let inc_resp = execute_dynamic_tool_call(
            &mut db,
            &caller,
            "thread_read",
            &json!({
                "thread_id": ref_thr.id,
                "view": "messages",
                "after_seq": s1,
                "limit": 2,
                "max_bytes": 16_384
            }),
            now + 14,
        );
        assert!(inc_resp.success);
        let inc = parse_tool_json(&inc_resp);
        let inc_seqs: Vec<i64> = inc["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["item_seq"].as_i64().unwrap())
            .collect();
        assert_eq!(inc_seqs, vec![s2, s3]);
        assert_eq!(inc["has_more"], json!(true));

        // E. Remote URI returns explicit offline error (no fabricated content).
        let remote_resp = execute_dynamic_tool_call(
            &mut db,
            &caller,
            "thread_read",
            &json!({
                "thread_id": "thread://home-pc/thr-remote-9",
                "view": "result"
            }),
            now + 15,
        );
        assert!(!remote_resp.success);
        let remote_json = parse_tool_json(&remote_resp);
        assert_eq!(remote_json["status_code"], json!(501));
        assert_eq!(remote_json["error"], json!("remote_host_offline"));

        // Verify URI parsing directly (thread://, primary sb://, and legacy workbench://).
        let p_local = parse_thread_reference_target(&format!("thread://{}", ref_thr.id)).unwrap();
        assert_eq!(p_local.thread_id, ref_thr.id);
        assert!(p_local.host_id.is_none());
        let p_sb =
            parse_thread_reference_target(&format!("sb://local/threads/{}", ref_thr.id)).unwrap();
        assert_eq!(p_sb.thread_id, ref_thr.id);
        assert!(p_sb.host_id.is_none());
        let p_legacy =
            parse_thread_reference_target(&format!("workbench://local/threads/{}", ref_thr.id))
                .unwrap();
        assert_eq!(p_legacy.thread_id, ref_thr.id);
        assert!(p_legacy.host_id.is_none());
        let p_remote = parse_thread_reference_target("thread://office-pc/thr-42").unwrap();
        assert_eq!(p_remote.host_id.as_deref(), Some("office-pc"));
        assert_eq!(p_remote.thread_id, "thr-42");

        (ws.id, ref_thr.id, vec![s1, s2, s3, s4])
    };

    // 2. Verify lightweight prompt injection via CoreRuntime -> Codex `turn/start`:
    //    - Harness prompt includes short label + canonical `thread://` URIs + read instructions
    //    - Full referenced transcript text is NEVER inlined, no turn counts fabricated
    //    - SQLite user transcript item keeps exact raw user text.
    let local_ref = ThreadReference::local(
        &ref_tid,
        "这是一个非常非常非常非常非常长需要截断的参考会话标题\n带换行",
        HarnessKind::Codex,
    );
    let remote_ref = ThreadReference::remote(
        "office-win",
        "thr-remote-88",
        "远端排查会话",
        HarnessKind::Agy,
    );
    let injected_preview = format_prompt_with_thread_references(
        "请基于引用会话输出发布清单。",
        &[local_ref.clone(), local_ref.clone(), remote_ref.clone()],
    );
    assert!(injected_preview.contains(&format!("thread://{ref_tid}")));
    assert!(injected_preview.contains("thread://office-win/thr-remote-88"));
    assert!(injected_preview.contains("thread_read"));
    assert!(injected_preview.contains("sb-cli thread read"));
    assert!(!injected_preview.contains("最终总结开始"));
    assert!(!injected_preview.contains("第一轮结论"));
    assert!(!injected_preview.contains("total_turns"));
    assert_eq!(
        injected_preview.matches(&format!("thread://{ref_tid}")).count(),
        1,
        "duplicate thread references must be deduplicated"
    );

    let captured_codex_prompt = Arc::new(Mutex::new(Option::<String>::None));
    let cap_clone = Arc::clone(&captured_codex_prompt);
    let codex_factory: CodexClientFactory = Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
        let cap = Arc::clone(&cap_clone);
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            loop {
                line.clear();
                if br.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let msg: Value = serde_json::from_str(line.trim()).unwrap();
                match msg.get("method").and_then(Value::as_str) {
                    Some("initialize") => write_json_line(
                        &mut s2c_write,
                        json!({
                            "id": msg["id"],
                            "result": {
                                "userAgent": "mock-codex/0.167.0",
                                "codexHome": "C:\\mock",
                                "platformFamily": "windows",
                                "platformOs": "windows"
                            }
                        }),
                    ),
                    Some("thread/start") => write_json_line(
                        &mut s2c_write,
                        json!({
                            "id": msg["id"],
                            "result": { "thread": { "id": "native-m409-1" }, "model": "gpt-6" }
                        }),
                    ),
                    Some("turn/start") => {
                        let text = msg["params"]["input"][0]["text"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        *cap.lock().unwrap() = Some(text);
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "id": msg["id"],
                                "result": { "turn": { "id": "turn-m409-1", "status": "inProgress", "items": [] } }
                            }),
                        );
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": "native-m409-1",
                                    "turn": { "id": "turn-m409-1", "status": "completed", "items": [], "durationMs": 10 }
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
        codex_factory,
    );
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: None,
            content: "请结合引用会话生成检查项".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::user(None, 1),
            references: vec![local_ref.clone(), remote_ref.clone()],
        })
        .unwrap();

    let mut created_tid = String::new();
    wait_for_event(&handle, &mut guard, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PromptSubmitted {
            thread, user_item, ..
        } => {
            created_tid = thread.id.clone();
            if let TranscriptItem::UserMessage { content, .. } = &user_item.item {
                assert_eq!(content, "请结合引用会话生成检查项");
            } else {
                panic!("expected UserMessage");
            }
            false
        }
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: ThreadRunState::Completed,
            ..
        } if thread_id == &created_tid => true,
        _ => false,
    });

    let dispatched_prompt = captured_codex_prompt
        .lock()
        .unwrap()
        .clone()
        .expect("Codex turn/start must receive prompt");
    assert!(dispatched_prompt.contains(&format!("thread://{ref_tid}")));
    assert!(dispatched_prompt.contains("thread://office-win/thr-remote-88"));
    assert!(dispatched_prompt.contains("请结合引用会话生成检查项"));
    assert!(!dispatched_prompt.contains("最终总结开始"));
    assert!(!dispatched_prompt.contains("TOOL_OUTPUT_MUST_NOT_LEAK"));

    // 3. Offline / manual bounded excerpt extraction via `UiCommand::ExtractThreadReferenceExcerpt`.
    handle
        .try_send(UiCommand::ExtractThreadReferenceExcerpt {
            target_draft_key: created_tid.clone(),
            reference: local_ref.clone(),
            max_bytes: 160,
        })
        .unwrap();
    let local_excerpt = match wait_for_event(&handle, &mut guard, Duration::from_secs(3), |ev| {
        matches!(ev, CoreEvent::ThreadReferenceExcerptReady(_))
    }) {
        CoreEvent::ThreadReferenceExcerptReady(ex) => ex,
        _ => unreachable!(),
    };
    assert!(local_excerpt.available);
    assert_eq!(local_excerpt.target_draft_key, created_tid);
    assert_eq!(local_excerpt.uri, format!("thread://{ref_tid}"));
    assert_eq!(local_excerpt.item_seq, Some(seqs_expected[3]));
    assert!(local_excerpt.truncated);
    assert!(local_excerpt.byte_len <= 160);
    let formatted_block = format_manual_thread_excerpt_block(
        &local_excerpt.title,
        &local_excerpt.uri,
        &local_excerpt.excerpt,
        local_excerpt.truncated,
    );
    let merged_draft = append_excerpt_to_draft_text("我的补充说明", &formatted_block);
    assert!(merged_draft.contains("我的补充说明"));
    assert!(merged_draft.contains(&format!("thread://{ref_tid}")));
    assert!(merged_draft.contains("已按字节上限截断"));

    // Remote reference reports unavailable cleanly instead of hanging or fabricating text.
    handle
        .try_send(UiCommand::ExtractThreadReferenceExcerpt {
            target_draft_key: created_tid,
            reference: remote_ref,
            max_bytes: 160,
        })
        .unwrap();
    let remote_excerpt = match wait_for_event(&handle, &mut guard, Duration::from_secs(3), |ev| {
        matches!(ev, CoreEvent::ThreadReferenceExcerptReady(_))
    }) {
        CoreEvent::ThreadReferenceExcerptReady(ex) => ex,
        _ => unreachable!(),
    };
    assert!(!remote_excerpt.available);
    assert!(remote_excerpt.unavailable_reason.is_some());

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(windows)]
#[test]
fn m4_10_codex_pi_agy_three_harness_delegation_and_concurrent_reads_e2e() {
    let dir = temp_test_dir("m4-10-three-harness");
    let db_path = dir.join("workbench.sqlite");
    let pi_sessions_dir = dir.join("pi-sessions");
    std::fs::create_dir_all(&pi_sessions_dir).unwrap();
    let now = unix_epoch_ms();

    // Seed workspace + user's active focused thread & active composer draft (must NEVER be cleared
    // or focus-stolen by any background delegation).
    let (ws_id, active_user_tid, saved_draft_text, saved_draft_version) = {
        let mut db = WorkbenchDb::open(&db_path).expect("open db");
        let ws = db
            .open_or_create_project(r"D:\m4-10-three-harness-ws", now)
            .expect("create project");
        let origin = SubmitOrigin::user(None, 0);
        let (active_thr, _, _) = db
            .submit_prompt(
                &ws.id,
                None,
                "用户当前专注的主会话",
                HarnessKind::Codex,
                None,
                None,
                &origin,
                now + 1,
            )
            .expect("create active thread");
        let draft_text = "用户正在输入的重要草稿，绝不能被后台委派清空";
        let draft_ver = 7_i64;
        db.save_draft_versioned(Some(&active_thr.id), draft_text, draft_ver, "[]", now + 2)
            .expect("save active draft");
        (ws.id, active_thr.id, draft_text.to_string(), draft_ver)
    };

    // 1. Codex shared server mock:
    //    - Thread 1 (`native-codex-parent`): invokes `delegate_start` (harness="codex"), receives
    //      `child_thread_id`, waits for child completion, then calls `thread_read` via `thread://<child>`.
    //    - Thread 2 (`native-codex-child`): automatically spawned in background by `CoreWorker`,
    //      emits finalized assistant message and completes -> transitions delegation to `Succeeded`.
    let codex_child_read_result = Arc::new(Mutex::new(Option::<Value>::None));
    let codex_child_tid_slot = Arc::new(Mutex::new(Option::<String>::None));
    let (codex_done_tx, codex_done_rx) = flume::bounded::<()>(1);
    let codex_read_out = Arc::clone(&codex_child_read_result);
    let codex_child_slot = Arc::clone(&codex_child_tid_slot);

    let codex_factory: CodexClientFactory = Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
        let read_out = Arc::clone(&codex_read_out);
        let child_slot = Arc::clone(&codex_child_slot);
        let done_tx = codex_done_tx.clone();

        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let mut thread_seq = 0usize;
            let mut child_tid_from_tool: Option<String> = None;

            loop {
                line.clear();
                if br.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let msg: Value = serde_json::from_str(line.trim()).unwrap();
                match msg.get("method").and_then(Value::as_str) {
                    Some("initialize") => write_json_line(
                        &mut s2c_write,
                        json!({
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
                        thread_seq += 1;
                        let ntid = if thread_seq == 1 {
                            "native-codex-parent".to_string()
                        } else {
                            format!("native-codex-child-{thread_seq}")
                        };
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "id": msg["id"],
                                "result": { "thread": { "id": ntid }, "model": "gpt-6" }
                            }),
                        );
                    }
                    Some("turn/start") => {
                        let ntid = msg["params"]["threadId"].as_str().unwrap().to_string();
                        if ntid == "native-codex-parent" {
                            write_json_line(
                                &mut s2c_write,
                                json!({
                                    "id": msg["id"],
                                    "result": { "turn": { "id": "turn-codex-parent", "status": "inProgress", "items": [] } }
                                }),
                            );
                            write_json_line(
                                &mut s2c_write,
                                json!({
                                    "method": "turn/started",
                                    "params": {
                                        "threadId": "native-codex-parent",
                                        "turn": { "id": "turn-codex-parent", "status": "inProgress", "items": [] }
                                    }
                                }),
                            );
                            // Trigger native dynamic tool `delegate_start` for a Codex child session.
                            write_json_line(
                                &mut s2c_write,
                                json!({
                                    "id": "codex-call-delegate-start",
                                    "method": "item/tool/call",
                                    "params": {
                                        "threadId": "native-codex-parent",
                                        "turnId": "turn-codex-parent",
                                        "callId": "call-cx-del-1",
                                        "tool": "delegate_start",
                                        "arguments": {
                                            "request_id": "m4-10-codex-req-1",
                                            "prompt": "执行 Codex 子任务并回报最终结论",
                                            "harness": "codex"
                                        }
                                    }
                                }),
                            );
                        } else {
                            // Background delegated Codex child thread!
                            let turn_id = format!("turn-{ntid}");
                            write_json_line(
                                &mut s2c_write,
                                json!({
                                    "id": msg["id"],
                                    "result": { "turn": { "id": turn_id, "status": "inProgress", "items": [] } }
                                }),
                            );
                            write_json_line(
                                &mut s2c_write,
                                json!({
                                    "method": "turn/started",
                                    "params": {
                                        "threadId": ntid,
                                        "turn": { "id": turn_id, "status": "inProgress", "items": [] }
                                    }
                                }),
                            );
                            write_json_line(
                                &mut s2c_write,
                                json!({
                                    "method": "item/completed",
                                    "params": {
                                        "threadId": ntid,
                                        "turnId": turn_id,
                                        "item": {
                                            "type": "agentMessage",
                                            "id": "codex-child-final-msg",
                                            "text": "CODEX_CHILD_RESULT_OK: 单机委派闭环验证通过"
                                        }
                                    }
                                }),
                            );
                            write_json_line(
                                &mut s2c_write,
                                json!({
                                    "method": "turn/completed",
                                    "params": {
                                        "threadId": ntid,
                                        "turn": { "id": turn_id, "status": "completed", "items": [], "durationMs": 15 }
                                    }
                                }),
                            );
                            // Now parent reads child's result via `thread://<child_tid>`!
                            if let Some(ref child_tid) = child_tid_from_tool {
                                write_json_line(
                                    &mut s2c_write,
                                    json!({
                                        "id": "codex-call-thread-read",
                                        "method": "item/tool/call",
                                        "params": {
                                            "threadId": "native-codex-parent",
                                            "turnId": "turn-codex-parent",
                                            "callId": "call-cx-read-1",
                                            "tool": "thread_read",
                                            "arguments": {
                                                "thread_id": format!("thread://{child_tid}"),
                                                "view": "result"
                                            }
                                        }
                                    }),
                                );
                            }
                        }
                    }
                    None if msg.get("id") == Some(&json!("codex-call-delegate-start")) => {
                        let text = msg["result"]["contentItems"][0]["text"]
                            .as_str()
                            .expect("delegate_start response text");
                        let parsed: Value = serde_json::from_str(text).unwrap();
                        let child_tid = parsed["delegation"]["child_thread_id"]
                            .as_str()
                            .expect("Codex delegate_start must auto-bind child_thread_id")
                            .to_string();
                        child_tid_from_tool = Some(child_tid.clone());
                        *child_slot.lock().unwrap() = Some(child_tid);
                    }
                    None if msg.get("id") == Some(&json!("codex-call-thread-read")) => {
                        let text = msg["result"]["contentItems"][0]["text"]
                            .as_str()
                            .expect("thread_read response text");
                        let parsed: Value = serde_json::from_str(text).unwrap();
                        *read_out.lock().unwrap() = Some(parsed);
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": "native-codex-parent",
                                    "turn": { "id": "turn-codex-parent", "status": "completed", "items": [], "durationMs": 30 }
                                }
                            }),
                        );
                        let _ = done_tx.try_send(());
                    }
                    _ => {}
                }
            }
        });
        Ok(CodexClient::from_io(s2c_read, c2s_write, None))
    });

    // 2. Pi RPC mock factory:
    //    - Parent Pi thread invokes REAL `workbench-cli.exe delegate start --harness pi` over
    //      the injected Windows Named Pipe + bearer token, creating a background Pi child session!
    //    - Child Pi thread completes with multi-message history so `thread read` (result & messages)
    //      can be exercised via REAL `workbench-cli.exe`.
    let pi_spawn_seq = Arc::new(AtomicUsize::new(0));
    let pi_parent_creds = Arc::new(Mutex::new(Option::<(String, String)>::None));
    let pi_child_tid_slot = Arc::new(Mutex::new(Option::<String>::None));
    let pi_sessions_root = pi_sessions_dir.clone();
    let pi_creds_ref = Arc::clone(&pi_parent_creds);
    let pi_child_ref = Arc::clone(&pi_child_tid_slot);

    let pi_factory: PiClientFactory = Arc::new(move |req: &PiSessionLaunchRequest| {
        let idx = pi_spawn_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let sid = format!("pi-m410-sess-{idx}");
        let sfile = pi_sessions_root.join(format!("{sid}.jsonl"));
        let cwd_str = req
            .cwd
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| r"D:\m4-10-three-harness-ws".to_string());
        write_valid_pi_jsonl_v3(&sfile, &sid, &cwd_str);

        let pipe_name = env_lookup(&req.env, ENV_SB_CONTROL_PIPE)
            .expect("Pi must receive SB_CONTROL_PIPE");
        let token = env_lookup(&req.env, ENV_SB_SESSION_TOKEN)
            .expect("Pi must receive SB_SESSION_TOKEN");
        assert_eq!(
            env_lookup(&req.env, ENV_WORKBENCH_CONTROL_PIPE).as_deref(),
            Some(pipe_name.as_str())
        );
        assert_eq!(
            env_lookup(&req.env, ENV_WORKBENCH_SESSION_TOKEN).as_deref(),
            Some(token.as_str())
        );
        if idx == 1 {
            *pi_creds_ref.lock().unwrap() = Some((pipe_name.clone(), token.clone()));
        }

        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
        let sfile_str = sfile.to_string_lossy().into_owned();
        let child_slot = Arc::clone(&pi_child_ref);

        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            loop {
                line.clear();
                if br.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let msg: Value = serde_json::from_str(line.trim()).unwrap();
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                let cmd = msg.get("type").and_then(Value::as_str).unwrap_or("");
                match cmd {
                    "get_state" => write_json_line(
                        &mut s2c_write,
                        json!({
                            "type": "response",
                            "id": id,
                            "command": "get_state",
                            "success": true,
                            "data": {
                                "sessionId": sid,
                                "sessionFile": sfile_str,
                                "isStreaming": false,
                                "thinkingLevel": "high"
                            }
                        }),
                    ),
                    "prompt" => {
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "type": "response",
                                "id": id,
                                "command": "prompt",
                                "success": true,
                                "data": {}
                            }),
                        );
                        write_json_line(&mut s2c_write, json!({ "type": "agent_start" }));
                        if idx == 1 {
                            // Spawn CLI on a helper thread so this mock Pi stays non-blocking.
                            let p_name = pipe_name.clone();
                            let tok = token.clone();
                            let slot = Arc::clone(&child_slot);
                            let cli_reply = thread::spawn(move || {
                                let (code, out, stderr) = run_workbench_cli(
                                    &p_name,
                                    &tok,
                                    &[
                                        "--format",
                                        "compact",
                                        "delegate",
                                        "start",
                                        "--request-id",
                                        "m4-10-pi-req-1",
                                        "--prompt",
                                        "执行 Pi 子任务并写入结果",
                                        "--harness",
                                        "pi",
                                    ],
                                );
                                assert_eq!(
                                    code, 0,
                                    "Pi workbench-cli delegate start failed: {out} / {stderr}"
                                );
                                let ctid = out["delegation"]["child_thread_id"]
                                    .as_str()
                                    .expect("Pi delegate start must bind child_thread_id")
                                    .to_string();
                                *slot.lock().unwrap() = Some(ctid.clone());
                                ctid
                            })
                            .join()
                            .unwrap();

                            write_json_line(
                                &mut s2c_write,
                                json!({
                                    "type": "message_end",
                                    "message": {
                                        "id": "pi-parent-msg-1",
                                        "role": "assistant",
                                        "content": [{ "type": "text", "text": format!("已委派 Pi 子会话 {cli_reply}") }]
                                    }
                                }),
                            );
                        } else {
                            write_json_line(
                                &mut s2c_write,
                                json!({
                                    "type": "message_end",
                                    "message": {
                                        "id": "pi-child-msg-1",
                                        "role": "assistant",
                                        "content": [{ "type": "text", "text": "PI_CHILD_RESULT_OK: 经 Named Pipe 自动派发并完成" }]
                                    }
                                }),
                            );
                        }
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "type": "agent_end",
                                "messages": []
                            }),
                        );
                    }
                    _ => write_json_line(
                        &mut s2c_write,
                        json!({
                            "type": "response",
                            "id": id,
                            "command": cmd,
                            "success": true,
                            "data": {}
                        }),
                    ),
                }
            }
        });
        Ok(PiClient::from_io(s2c_read, c2s_write))
    });

    // 3. agy ACP mock factory:
    //    - Parent agy thread invokes REAL `workbench-cli.exe delegate start --harness agy` over
    //      Named Pipe, spawning a background agy child session that completes and persists result.
    let agy_spawn_seq = Arc::new(AtomicUsize::new(0));
    let agy_parent_creds = Arc::new(Mutex::new(Option::<(String, String)>::None));
    let agy_child_tid_slot = Arc::new(Mutex::new(Option::<String>::None));
    let agy_creds_ref = Arc::clone(&agy_parent_creds);
    let agy_child_ref = Arc::clone(&agy_child_tid_slot);

    let agy_factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let idx = agy_spawn_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let sid = format!("agy-m410-sess-{idx}");
        let pipe_name = env_lookup(&req.env, ENV_SB_CONTROL_PIPE)
            .expect("agy must receive SB_CONTROL_PIPE");
        let token = env_lookup(&req.env, ENV_SB_SESSION_TOKEN)
            .expect("agy must receive SB_SESSION_TOKEN");
        assert_eq!(
            env_lookup(&req.env, ENV_WORKBENCH_CONTROL_PIPE).as_deref(),
            Some(pipe_name.as_str())
        );
        assert_eq!(
            env_lookup(&req.env, ENV_WORKBENCH_SESSION_TOKEN).as_deref(),
            Some(token.as_str())
        );
        if idx == 1 {
            *agy_creds_ref.lock().unwrap() = Some((pipe_name.clone(), token.clone()));
        }

        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
        let child_slot = Arc::clone(&agy_child_ref);

        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            loop {
                line.clear();
                if br.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let msg: Value = serde_json::from_str(line.trim()).unwrap();
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                match method {
                    "initialize" => write_json_line(
                        &mut s2c_write,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": 1,
                                "agentCapabilities": { "loadSession": true }
                            }
                        }),
                    ),
                    "session/new" => write_json_line(
                        &mut s2c_write,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "sessionId": sid,
                                "configOptions": [],
                                "models": { "availableModels": [] }
                            }
                        }),
                    ),
                    "session/prompt" => {
                        if idx == 1 {
                            let p_name = pipe_name.clone();
                            let tok = token.clone();
                            let slot = Arc::clone(&child_slot);
                            let ctid = thread::spawn(move || {
                                let (code, out, stderr) = run_workbench_cli(
                                    &p_name,
                                    &tok,
                                    &[
                                        "--format",
                                        "compact",
                                        "delegate",
                                        "start",
                                        "--request-id",
                                        "m4-10-agy-req-1",
                                        "--prompt",
                                        "执行 agy 子任务并输出最终结论",
                                        "--harness",
                                        "agy",
                                    ],
                                );
                                assert_eq!(
                                    code, 0,
                                    "agy workbench-cli delegate start failed: {out} / {stderr}"
                                );
                                let c = out["delegation"]["child_thread_id"]
                                    .as_str()
                                    .expect("agy delegate start must bind child_thread_id")
                                    .to_string();
                                *slot.lock().unwrap() = Some(c.clone());
                                c
                            })
                            .join()
                            .unwrap();

                            write_json_line(
                                &mut s2c_write,
                                json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": sid,
                                        "update": {
                                            "sessionUpdate": "agent_message_chunk",
                                            "content": { "type": "text", "text": format!("已委派 agy 子会话 {ctid}") }
                                        }
                                    }
                                }),
                            );
                        } else {
                            write_json_line(
                                &mut s2c_write,
                                json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": sid,
                                        "update": {
                                            "sessionUpdate": "agent_message_chunk",
                                            "content": { "type": "text", "text": "AGY_CHILD_RESULT_OK: ACP 子会话委派闭环完成" }
                                        }
                                    }
                                }),
                            );
                        }
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "stopReason": "end_turn" }
                            }),
                        );
                    }
                    _ => {}
                }
            }
        });
        Ok(AgyClient::from_io(s2c_read, c2s_write))
    });

    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        Some(codex_factory),
        Some(pi_factory),
        Some(agy_factory),
    );
    let mut guard = EventSeqGuard::new();

    // Launch all three parent sessions (Codex, Pi, agy) concurrently!
    for (harness, label) in [
        (HarnessKind::Codex, "Codex 父委派任务"),
        (HarnessKind::Pi, "Pi 父委派任务"),
        (HarnessKind::Agy, "agy 父委派任务"),
    ] {
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: label.into(),
                harness,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::Delegation {
                    request_id: format!("parent-seed-{}", harness.code()),
                    parent_thread_id: active_user_tid.clone(),
                },
                references: Vec::new(),
            })
            .unwrap();
    }

    // Wait for Codex parent+child tool cycle to finish.
    codex_done_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("Codex delegation + thread_read cycle must complete");

    // Poll ControlClient until all 3 delegations reach `Succeeded` with persisted native acceptance.
    let mut delegation_origins_seen = 0usize;
    let deadline = Instant::now() + Duration::from_secs(10);
    let final_delegations = loop {
        while let Some(ev) = handle.recv_event_timeout(Duration::from_millis(30)) {
            assert!(guard.accept_seq(ev.seq));
            if let CoreEvent::PromptSubmitted { origin, .. } = ev.event {
                assert!(
                    !origin.is_user(),
                    "background delegation must NEVER emit SubmitOrigin::User"
                );
                delegation_origins_seen += 1;
            }
        }
        let list = handle
            .control()
            .list_delegations(DelegationListFilter::default())
            .expect("list delegations");
        if list.len() == 3 && list.iter().all(|d| d.phase == DelegationPhase::Succeeded) {
            break list;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for all 3 delegations to reach Succeeded; current: {list:?}"
        );
    };
    assert!(delegation_origins_seen >= 3);

    // Verify all 3 delegations persisted exact Harness-specific native acceptance evidence & child IDs.
    let codex_del = final_delegations
        .iter()
        .find(|d| d.harness == HarnessKind::Codex)
        .expect("codex delegation");
    assert!(matches!(
        codex_del.native_acceptance,
        Some(NativeAcceptanceEvidence::Codex { .. })
    ));
    assert!(codex_del.result_cursor_seq.is_some());

    let pi_del = final_delegations
        .iter()
        .find(|d| d.harness == HarnessKind::Pi)
        .expect("pi delegation");
    assert!(matches!(
        pi_del.native_acceptance,
        Some(NativeAcceptanceEvidence::Pi { .. })
    ));
    assert!(pi_del.result_cursor_seq.is_some());

    let agy_del = final_delegations
        .iter()
        .find(|d| d.harness == HarnessKind::Agy)
        .expect("agy delegation");
    assert!(matches!(
        agy_del.native_acceptance,
        Some(NativeAcceptanceEvidence::Agy { .. })
    ));
    assert!(agy_del.result_cursor_seq.is_some());

    // Verify Codex parent read its child's result accurately via `thread://<child_id>`.
    let codex_read_val = codex_child_read_result
        .lock()
        .unwrap()
        .clone()
        .expect("Codex parent must have read child result");
    assert_eq!(
        codex_read_val["result"]["content"],
        json!("CODEX_CHILD_RESULT_OK: 单机委派闭环验证通过")
    );

    // Concurrent cross-process `workbench-cli.exe thread read` across Pi & agy credentials reading
    // all 3 delegated child threads in both `result` and `messages` paginated views simultaneously!
    let (pi_pipe, pi_tok) = pi_parent_creds.lock().unwrap().clone().expect("pi creds");
    let (agy_pipe, agy_tok) = agy_parent_creds.lock().unwrap().clone().expect("agy creds");
    let codex_child_tid = codex_child_tid_slot
        .lock()
        .unwrap()
        .clone()
        .expect("codex child tid");
    let pi_child_tid = pi_child_tid_slot
        .lock()
        .unwrap()
        .clone()
        .expect("pi child tid");
    let agy_child_tid = agy_child_tid_slot
        .lock()
        .unwrap()
        .clone()
        .expect("agy child tid");

    let jobs: Vec<(String, String, String, &str, &str)> = vec![
        (
            pi_pipe.clone(),
            pi_tok.clone(),
            format!("thread://{pi_child_tid}"),
            "result",
            "PI_CHILD_RESULT_OK",
        ),
        (
            pi_pipe.clone(),
            pi_tok.clone(),
            format!("thread://{codex_child_tid}"),
            "messages",
            "CODEX_CHILD_RESULT_OK",
        ),
        (
            agy_pipe.clone(),
            agy_tok.clone(),
            format!("thread://{agy_child_tid}"),
            "result",
            "AGY_CHILD_RESULT_OK",
        ),
        (
            agy_pipe,
            agy_tok,
            format!("thread://{pi_child_tid}"),
            "messages",
            "PI_CHILD_RESULT_OK",
        ),
    ];

    let workers: Vec<_> = jobs
        .into_iter()
        .map(|(pipe, tok, uri, view, expected_substr)| {
            thread::spawn(move || {
                let (code, body, stderr) = run_workbench_cli(
                    &pipe,
                    &tok,
                    &[
                        "--format",
                        "compact",
                        "thread",
                        "read",
                        "--thread-id",
                        &uri,
                        "--view",
                        view,
                        "--limit",
                        "10",
                        "--max-bytes",
                        "16384",
                    ],
                );
                assert_eq!(code, 0, "concurrent thread read failed: {body} / {stderr}");
                assert_eq!(body["ok"], json!(true));
                assert_eq!(body["view"], json!(view));
                assert!(
                    body.to_string().contains(expected_substr),
                    "expected '{expected_substr}' in {body}"
                );
                assert!(body.get("total_turns").is_none());
            })
        })
        .collect();
    for w in workers {
        w.join().expect("concurrent CLI reader must succeed");
    }

    // Verify user's active composer draft remained completely intact (zero draft clear / zero focus steal).
    handle.shutdown();
    {
        let db = WorkbenchDb::open(&db_path).expect("reopen db");
        let draft = db
            .load_draft_record(Some(&active_user_tid))
            .expect("load draft")
            .expect("user draft must survive background delegations untouched");
        assert_eq!(draft.text, saved_draft_text);
        assert_eq!(draft.version, saved_draft_version);

        // Verify all 3 child threads persisted parent lineage & delegation_request_id.
        for del in &final_delegations {
            let child_id = del.child_thread_id.as_deref().unwrap();
            let meta = db
                .get_thread_metadata(child_id, unix_epoch_ms())
                .unwrap()
                .expect("child thread exists");
            assert_eq!(meta.parent_thread_id, del.parent_thread_id);
            assert_eq!(meta.delegation_request_id.as_deref(), Some(del.id.as_str()));
            assert_eq!(meta.delegation_phase, Some(DelegationPhase::Succeeded));
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(windows)]
#[test]
fn m4_10_pi_jsonl_v3_cold_resume_empty_config_and_post_resume_delegation() {
    let dir = temp_test_dir("m4-10-pi-cold-resume");
    let db_path = dir.join("workbench.sqlite");
    let pi_sessions_dir = dir.join("pi-sessions");
    std::fs::create_dir_all(&pi_sessions_dir).unwrap();
    let workspace_path = r"D:\m4-10-pi-cold-ws";

    let spawn_count = Arc::new(AtomicUsize::new(0));
    let resumed_files_seen = Arc::new(Mutex::new(Vec::<Option<PathBuf>>::new()));
    let config_calls_after_resume = Arc::new(Mutex::new(Vec::<String>::new()));
    let post_resume_child_tid = Arc::new(Mutex::new(Option::<String>::None));

    let spawn_c = Arc::clone(&spawn_count);
    let resumed_c = Arc::clone(&resumed_files_seen);
    let cfg_c = Arc::clone(&config_calls_after_resume);
    let child_c = Arc::clone(&post_resume_child_tid);
    let sessions_root = pi_sessions_dir.clone();

    let pi_factory: PiClientFactory = Arc::new(move |req: &PiSessionLaunchRequest| {
        let gen_idx = spawn_c.fetch_add(1, Ordering::SeqCst) + 1;
        resumed_c.lock().unwrap().push(req.session_file.clone());

        let (sid, sfile) = if let Some(ref existing_file) = req.session_file {
            let header = read_pi_session_header(existing_file)
                .expect("cold-resumed session file must have valid JSONL v3 header");
            (header.id, existing_file.clone())
        } else {
            let new_sid = format!("pi-cold-v3-sid-{gen_idx}");
            let new_file = sessions_root.join(format!("{new_sid}.jsonl"));
            let cwd_str = req
                .cwd
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| workspace_path.to_string());
            write_valid_pi_jsonl_v3(&new_file, &new_sid, &cwd_str);
            (new_sid, new_file)
        };

        let pipe_name = env_lookup(&req.env, ENV_SB_CONTROL_PIPE)
            .expect("Pi must receive SB_CONTROL_PIPE");
        let token = env_lookup(&req.env, ENV_SB_SESSION_TOKEN)
            .expect("Pi must receive SB_SESSION_TOKEN");
        assert_eq!(
            env_lookup(&req.env, ENV_WORKBENCH_CONTROL_PIPE).as_deref(),
            Some(pipe_name.as_str())
        );
        assert_eq!(
            env_lookup(&req.env, ENV_WORKBENCH_SESSION_TOKEN).as_deref(),
            Some(token.as_str())
        );
        let is_cold_resumed_parent = req.session_file.is_some();

        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
        let sfile_str = sfile.to_string_lossy().into_owned();
        let cfg_log = Arc::clone(&cfg_c);
        let child_slot = Arc::clone(&child_c);

        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let mut current_model = "anthropic/claude-sonnet-4".to_string();
            let mut current_thinking = "medium".to_string();

            loop {
                line.clear();
                if br.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let msg: Value = serde_json::from_str(line.trim()).unwrap();
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                let cmd = msg.get("type").and_then(Value::as_str).unwrap_or("");
                match cmd {
                    "get_state" => write_json_line(
                        &mut s2c_write,
                        json!({
                            "type": "response",
                            "id": id,
                            "command": "get_state",
                            "success": true,
                            "data": {
                                "sessionId": sid,
                                "sessionFile": sfile_str,
                                "isStreaming": false,
                                "thinkingLevel": current_thinking,
                                "model": { "provider": "anthropic", "id": current_model }
                            }
                        }),
                    ),
                    "set_model" => {
                        let prov = msg["provider"].as_str().unwrap_or("anthropic");
                        let mid = msg["modelId"].as_str().unwrap_or("claude-sonnet-4");
                        current_model = format!("{prov}/{mid}");
                        if is_cold_resumed_parent {
                            cfg_log
                                .lock()
                                .unwrap()
                                .push(format!("set_model:{current_model}"));
                        }
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "type": "response",
                                "id": id,
                                "command": "set_model",
                                "success": true,
                                "data": { "provider": prov, "id": mid }
                            }),
                        );
                    }
                    "set_thinking_level" => {
                        let lvl = msg["level"].as_str().unwrap_or("high");
                        current_thinking = lvl.to_string();
                        if is_cold_resumed_parent {
                            cfg_log
                                .lock()
                                .unwrap()
                                .push(format!("set_thinking:{lvl}"));
                        }
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "type": "response",
                                "id": id,
                                "command": "set_thinking_level",
                                "success": true,
                                "data": { "level": lvl }
                            }),
                        );
                    }
                    "prompt" => {
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "type": "response",
                                "id": id,
                                "command": "prompt",
                                "success": true,
                                "data": {}
                            }),
                        );
                        write_json_line(&mut s2c_write, json!({ "type": "agent_start" }));
                        if is_cold_resumed_parent {
                            // After cold resume, verify follow-up + delegation over Named Pipe works!
                            let p_name = pipe_name.clone();
                            let tok = token.clone();
                            let slot = Arc::clone(&child_slot);
                            let ctid = thread::spawn(move || {
                                let (code, out, stderr) = run_workbench_cli(
                                    &p_name,
                                    &tok,
                                    &[
                                        "--format",
                                        "compact",
                                        "delegate",
                                        "start",
                                        "--request-id",
                                        "pi-post-resume-del-1",
                                        "--prompt",
                                        "冷续后派发的 Pi 子任务",
                                        "--harness",
                                        "pi",
                                    ],
                                );
                                assert_eq!(
                                    code, 0,
                                    "post-resume Pi delegation failed: {out} / {stderr}"
                                );
                                let id = out["delegation"]["child_thread_id"]
                                    .as_str()
                                    .expect("child_thread_id")
                                    .to_string();
                                *slot.lock().unwrap() = Some(id.clone());
                                id
                            })
                            .join()
                            .unwrap();
                            write_json_line(
                                &mut s2c_write,
                                json!({
                                    "type": "message_end",
                                    "message": {
                                        "id": "pi-resumed-reply",
                                        "role": "assistant",
                                        "content": [{ "type": "text", "text": format!("冷续后主会话正常，已委派 {ctid}") }]
                                    }
                                }),
                            );
                        } else {
                            write_json_line(
                                &mut s2c_write,
                                json!({
                                    "type": "message_end",
                                    "message": {
                                        "id": "pi-post-resume-child-reply",
                                        "role": "assistant",
                                        "content": [{ "type": "text", "text": "PI_POST_RESUME_CHILD_OK" }]
                                    }
                                }),
                            );
                        }
                        write_json_line(
                            &mut s2c_write,
                            json!({ "type": "agent_end", "messages": [] }),
                        );
                    }
                    _ => write_json_line(
                        &mut s2c_write,
                        json!({
                            "type": "response",
                            "id": id,
                            "command": cmd,
                            "success": true,
                            "data": {}
                        }),
                    ),
                }
            }
        });
        Ok(PiClient::from_io(s2c_read, c2s_write))
    });

    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        None,
        Some(pi_factory),
        None,
    );
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: workspace_path.into(),
        })
        .unwrap();
    let ws_id = match wait_for_event(&handle, &mut guard, Duration::from_secs(3), |ev| {
        matches!(ev, CoreEvent::WorkspaceOpened { .. })
    }) {
        CoreEvent::WorkspaceOpened { project, .. } => project.id,
        _ => unreachable!(),
    };

    // 1. Create an empty Pi thread with explicit model & thinking level, then prepare native session.
    handle
        .try_send(UiCommand::CreateThread {
            workspace_id: ws_id.clone(),
            title: "Pi 空会话冷续与委派验证".into(),
            harness: HarnessKind::Pi,
            model_id: Some("anthropic/claude-opus-4".into()),
            thinking_level: Some(ThinkingLevel::Max),
            native_session_id: None,
        })
        .unwrap();
    let pi_tid = match wait_for_event(&handle, &mut guard, Duration::from_secs(3), |ev| {
        matches!(ev, CoreEvent::ThreadCreated { .. })
    }) {
        CoreEvent::ThreadCreated { thread, .. } => thread.id,
        _ => unreachable!(),
    };

    handle
        .try_send(UiCommand::PreparePiSession {
            thread_id: pi_tid.clone(),
        })
        .unwrap();
    let mut original_sid = String::new();
    let mut original_sfile = String::new();
    wait_for_event(&handle, &mut guard, Duration::from_secs(5), |ev| match ev {
        CoreEvent::NativeSessionUpdated {
            thread_id,
            native_session_id: Some(sid),
        } if thread_id == &pi_tid => {
            original_sid = sid.clone();
            false
        }
        CoreEvent::NativeSessionFileUpdated {
            thread_id,
            native_session_file: Some(sf),
        } if thread_id == &pi_tid => {
            original_sfile = sf.clone();
            true
        }
        _ => false,
    });
    assert_eq!(original_sid, "pi-cold-v3-sid-1");
    let inspected =
        inspect_pi_session_file(Path::new(&original_sfile), Some(&original_sid), Some(workspace_path))
            .expect("inspect v3 jsonl");
    assert_eq!(inspected.header.version, 3);
    assert_eq!(inspected.header.id, original_sid);

    // 2. Reclaim idle Pi process cleanly.
    handle
        .try_send(UiCommand::ReclaimIdleProcess {
            harness: HarnessKind::Pi,
        })
        .unwrap();
    wait_for_event(&handle, &mut guard, Duration::from_secs(5), |ev| {
        matches!(
            ev,
            CoreEvent::ProcessReclaimUpdated(r)
                if r.harness == HarnessKind::Pi && r.phase == ReclaimPhase::Reclaimed
        )
    });

    // 3. Submit follow-up prompt after reclaim -> triggers cold resume with SAME JSONL v3 file,
    //    restores empty-session model & thinking config, and delegates a Pi child session!
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id,
            thread_id: Some(pi_tid.clone()),
            content: "冷续后首条用户消息".into(),
            harness: HarnessKind::Pi,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::user(Some(&pi_tid), 1),
            references: Vec::new(),
        })
        .unwrap();

    // Wait until post-resume delegation reaches Succeeded.
    let deadline = Instant::now() + Duration::from_secs(8);
    let del = loop {
        let _ = handle.recv_event_timeout(Duration::from_millis(30));
        let list = handle
            .control()
            .list_delegations(DelegationListFilter {
                parent_thread_id: Some(pi_tid.clone()),
                ..Default::default()
            })
            .expect("list pi delegations");
        if let Some(rec) = list.into_iter().find(|r| r.phase == DelegationPhase::Succeeded) {
            break rec;
        }
        assert!(
            Instant::now() < deadline,
            "post-resume Pi delegation did not reach Succeeded"
        );
    };

    assert_eq!(del.child_thread_id, *post_resume_child_tid.lock().unwrap());
    let resumed_list = resumed_files_seen.lock().unwrap().clone();
    assert!(
        resumed_list
            .iter()
            .any(|p| p.as_ref().is_some_and(|f| f == Path::new(&original_sfile))),
        "second spawn must cold-resume exact JSONL v3 sessionFile: {resumed_list:?}"
    );
    let restored_cfg = config_calls_after_resume.lock().unwrap().clone();
    assert!(
        restored_cfg.iter().any(|c| c == "set_model:anthropic/claude-opus-4"),
        "cold resume must restore empty-session model: {restored_cfg:?}"
    );
    assert!(
        restored_cfg.iter().any(|c| c == "set_thinking:xhigh"),
        "cold resume must restore empty-session thinking level: {restored_cfg:?}"
    );

    handle.shutdown();
    {
        let db = WorkbenchDb::open(&db_path).expect("reopen db");
        let parent_meta = db
            .get_thread_metadata(&pi_tid, unix_epoch_ms())
            .unwrap()
            .expect("parent pi meta");
        assert_eq!(parent_meta.native_session_id.as_deref(), Some(original_sid.as_str()));
        assert_eq!(parent_meta.model_id.as_deref(), Some("anthropic/claude-opus-4"));
        assert_eq!(parent_meta.thinking_level, Some(ThinkingLevel::Max));
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// Live local `pi` CLI cold-resume probe (`M4-10`).
///
/// Discovers `pi` via `WORKBENCH_PI_PATH` / `PATH` / `%APPDATA%\npm\pi.cmd|pi.exe`.
/// Marked `#[ignore]` so offline/CI environments without `pi` installed stay green; run explicitly:
/// `cargo test -p workbench-core --test m4_delegation_e2e m4_10_live_pi_cli_cold_resume_probe -- --ignored --nocapture`
#[test]
#[ignore = "live local pi CLI probe (requires pi installed or WORKBENCH_PI_PATH)"]
fn m4_10_live_pi_cli_cold_resume_probe() {
    let pi_bin = discover_pi_binary(None).expect(
        "live pi CLI not found via WORKBENCH_PI_PATH / PATH / %APPDATA%\\npm (install pi or set WORKBENCH_PI_PATH)",
    );
    let workdir = temp_test_dir("m4-10-live-pi-probe");

    // 1. Spawn real `pi --mode rpc`, verify non-empty sessionId & sessionFile, configure thinking.
    let mut cfg1 = PiLaunchConfig::for_binary(pi_bin.clone());
    cfg1.cwd = Some(workdir.clone());
    let mut client1 = PiClient::spawn(&cfg1).expect("spawn live pi --mode rpc (gen 1)");
    let state1 = client1.get_state().expect("live pi get_state (gen 1)");
    assert!(
        !state1.session_id.trim().is_empty(),
        "live pi must report non-empty sessionId"
    );
    let session_file = PathBuf::from(
        state1
            .session_file
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .expect("live pi must report native JSONL v3 sessionFile"),
    );
    let _ = client1.set_thinking_level("high");
    client1
        .shutdown(Duration::from_secs(3))
        .expect("shutdown live pi gen 1 cleanly");

    // Pi 1.10.0 defers creating `sessionFile` on disk until the first message persists.
    // Verify both:
    // (a) CoreRuntime safely handles an unpersisted empty `sessionFile` on cold resume without
    //     `os error 3` (restarting cleanly and preserving SQLite thinking_level);
    // (b) `--session <file>` preserves the exact `sessionId` once a JSONL v3 file exists on disk.
    let deferred_persistence = !session_file.is_file();
    if deferred_persistence {
        let db_path = workdir.join("unpersisted-pi-resume.db");
        let tid = {
            let mut db = WorkbenchDb::open(&db_path).expect("open db");
            let now = unix_epoch_ms();
            let ws = db
                .open_or_create_project(&workdir.to_string_lossy(), now)
                .expect("open workspace");
            let thr = db
                .create_thread(
                    &ws.id,
                    "Pi 1.10.0 未落盘空会话冷续探针",
                    HarnessKind::Pi,
                    None,
                    Some(ThinkingLevel::High),
                    None,
                    now,
                )
                .expect("create thread");
            db.update_thread_native_session_with_file(
                &thr.id,
                Some(&state1.session_id),
                Some(&session_file.to_string_lossy()),
                now,
            )
            .expect("seed unpersisted sessionFile");
            thr.id
        };

        let pi_bin_for_factory = pi_bin.clone();
        let live_factory: PiClientFactory = Arc::new(move |req: &PiSessionLaunchRequest| {
            let mut cfg = PiLaunchConfig::for_binary(pi_bin_for_factory.clone());
            cfg.cwd = req.cwd.clone();
            if let Some(ref sf) = req.session_file {
                cfg = cfg.with_session_file(sf);
            }
            if let Some(ref prompt) = req.append_system_prompt {
                cfg = cfg.with_append_system_prompt(prompt);
            }
            cfg.env = req.env.clone();
            PiClient::spawn(&cfg)
        });
        let handle = CoreRuntime::spawn_file_with_factories(
            db_path.clone(),
            CoreRuntimeConfig::default().with_pi_idle_reclaim_timeout(None),
            None,
            Some(live_factory),
        );
        let mut guard = EventSeqGuard::new();
        handle
            .try_send(UiCommand::PreparePiSession {
                thread_id: tid.clone(),
            })
            .expect("send PreparePiSession");
        let ev = wait_for_event(&handle, &mut guard, Duration::from_secs(20), |ev| match ev {
            CoreEvent::NativeSessionUpdated {
                thread_id,
                native_session_id,
            } if thread_id == &tid => {
                assert!(
                    native_session_id
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty()),
                    "live Pi empty-session cold start must bind a valid sessionId"
                );
                true
            }
            CoreEvent::Error { operation, message } => {
                panic!("unpersisted Pi empty session cold resume must not fail ({operation}): {message}");
            }
            _ => false,
        });
        assert!(matches!(ev, CoreEvent::NativeSessionUpdated { .. }));
        handle.shutdown();

        // Materialize the JSONL v3 header for `session_file` to exercise `--session <file>`
        // resume against real `pi` CLI without requiring network model calls.
        if let Some(parent) = session_file.parent() {
            std::fs::create_dir_all(parent).expect("create live pi session dir");
        }
        let header_line = serde_json::json!({
            "type": "session",
            "version": 3,
            "id": state1.session_id,
            "timestamp": "2026-12-16T00:00:00.000Z",
            "cwd": workdir.to_string_lossy(),
        });
        std::fs::write(&session_file, format!("{header_line}\n"))
            .expect("write JSONL v3 header for live --session probe");
    }

    let header1 = read_pi_session_header(&session_file)
        .expect("live pi sessionFile must carry valid JSONL v3 header");
    assert_eq!(header1.version, 3);
    assert_eq!(header1.id, state1.session_id);

    // 2. Cold-resume with `--session <sessionFile>` and verify identical `sessionId`.
    let mut cfg2 = PiLaunchConfig::for_binary(pi_bin).with_session_file(session_file.clone());
    cfg2.cwd = Some(workdir.clone());
    let mut client2 = PiClient::spawn(&cfg2).expect("spawn live pi --mode rpc (gen 2 cold resume)");
    let state2 = client2.get_state().expect("live pi get_state (gen 2)");
    assert_eq!(
        state2.session_id, state1.session_id,
        "live pi cold resume must preserve exact native sessionId"
    );
    client2
        .shutdown(Duration::from_secs(3))
        .expect("shutdown live pi gen 2 cleanly");

    if deferred_persistence && let Some(parent) = session_file.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
    let _ = std::fs::remove_dir_all(&workdir);
}
