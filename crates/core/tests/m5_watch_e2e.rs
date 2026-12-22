//! End-to-end integration tests for M5 persistent Watch engine (`M5-01`, `M5-02`, `M5-03`):
//! 1. Three-Harness watch terminal settlement (`Codex` + `Pi` + `agy`):
//!    - `needsInput` (pending approval/question) NEVER consumes a watch;
//!    - `agy` foreground completion while Gate-4 is non-zero (detached task / wake window /
//!      `Running` / `Unknown`) keeps the watch `Armed`, and settles cleanly once Gate-4 reaches
//!      zero AND native status confirms `CASCADE_RUN_STATUS_IDLE`;
//!    - `workbench-cli.exe` + Named Pipe (`delegate start --watch`, `thread watch`, `thread watches`)
//!      and Codex `dynamicTools` (`delegate_start` with `watch: true`, `thread_watch`, `thread_watches`).
//! 2. Busy-parent coalesced wake + native acceptance proof + zero UI interference:
//!    - Multiple child threads finish while parent is busy -> parent turn uninterrupted, watches
//!      held in `PendingDelivery`, then coalesced into a SINGLE `SubmitOrigin::WatchWake { watch_ids }`
//!      containing canonical `thread://` URIs & outcomes only (never full child transcript);
//!    - Zero focus steal & zero user draft clearing (`WorkbenchStore` + SQLite draft version check);
//!    - Valid native acceptance marks `Delivered` + persists `delivery_acceptance_json`;
//!      explicit pre-dispatch JSON-RPC error reverts to `PendingDelivery` and retries cleanly;
//!      mid-dispatch disconnect (unknown acceptance) marks `Undeliverable` and NEVER re-sends.
//! 3. Crash/restart recovery, deadline `TimedOut`, and active `thread cancel` / `StopTurn` cleanup:
//!    - Already-terminal `Armed` -> idempotently promoted to `PendingDelivery` & drained;
//!    - `Delivering` across crash -> `Undeliverable` (zero duplicate wake);
//!    - Running target interrupted by restart -> `Cancelled` (`Interrupted`);
//!    - Expired `Armed` -> `TimedOut` (both on startup and live timer tick);
//!    - Active `UiCommand::StopTurn` & `workbench-cli thread cancel` cancel undelivered watches
//!      immediately and prevent spurious wakes.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, params};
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
use workbench_core::delegation::NativeAcceptanceEvidence;
use workbench_core::harness::agy::AgyClient;
use workbench_core::harness::codex::CodexClient;
use workbench_core::harness::pi::PiClient;
use workbench_core::model::{
    HarnessKind, SubmitOrigin, ThreadRunState, TranscriptItem, TurnMetrics, WorkbenchStore,
};
use workbench_core::process::{ENV_SB_PARENT_PID, ENV_WORKBENCH_PARENT_PID};
use workbench_core::store::{WorkbenchDb, unix_epoch_ms};
use workbench_core::watch::{
    InitialTerminalSnapshot, LIFECYCLE_BOUND_WATCH_EXPIRES_AT_MS, RegisterWatchRequest,
    WatchListFilter, WatchRecord, WatchState, WatchTerminalOutcome,
    claim_pending_watches_for_parent, register_watch,
};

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
            assert!(candidate.is_file(), "missing built sb-cli binary");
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

fn set_agy_native_status(agy_home: &Path, session_id: &str, status: Option<&str>) {
    let cli_root = agy_home.join(".gemini").join("antigravity-cli");
    std::fs::create_dir_all(&cli_root).expect("create agy cli_root");
    let db_path = cli_root.join("conversation_summaries.db");
    let conn = Connection::open(&db_path).expect("open agy conversation_summaries.db");
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            status TEXT,
            parent_conversation_id TEXT
         );",
    )
    .expect("create conversation_summaries table");
    match status {
        Some(s) => {
            conn.execute(
                "INSERT INTO conversation_summaries (conversation_id, status, parent_conversation_id)
                 VALUES (?1, ?2, NULL)
                 ON CONFLICT(conversation_id) DO UPDATE SET status = excluded.status",
                params![session_id, s],
            )
            .expect("upsert agy native status");
        }
        None => {
            conn.execute(
                "DELETE FROM conversation_summaries WHERE conversation_id = ?1",
                params![session_id],
            )
            .expect("delete agy native status");
        }
    }
}

fn write_agy_native_transcript(agy_home: &Path, session_id: &str, entries: &[Value]) {
    let log_dir = agy_home
        .join(".gemini")
        .join("antigravity-cli")
        .join("brain")
        .join(session_id)
        .join(".system_generated")
        .join("logs");
    std::fs::create_dir_all(&log_dir).expect("create agy brain logs dir");
    let mut body = String::new();
    for entry in entries {
        body.push_str(&serde_json::to_string(entry).unwrap());
        body.push('\n');
    }
    std::fs::write(log_dir.join("transcript.jsonl"), body).expect("write agy transcript.jsonl");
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

fn wait_until<F>(timeout: Duration, mut pred: F)
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return;
        }
        thread::sleep(Duration::from_millis(30));
    }
    panic!("timed out waiting for condition after {timeout:?}");
}

#[cfg(windows)]
#[test]
fn m5_01_three_harness_watch_settlement_needs_input_and_agy_gate4_e2e() {
    let dir = temp_test_dir("m5-01-three-harness-watch");
    let db_path = dir.join("workbench.sqlite");
    let pi_sessions_dir = dir.join("pi-sessions");
    let agy_home = dir.join("agy-home");
    std::fs::create_dir_all(&pi_sessions_dir).unwrap();
    std::fs::create_dir_all(&agy_home).unwrap();
    let now = unix_epoch_ms();

    let ws_id = {
        let mut db = WorkbenchDb::open(&db_path).expect("open db");
        db.open_or_create_project(r"D:\m5-01-watch-ws", now)
            .expect("create project")
            .id
    };

    // --- 1. Codex mock: parent starts child via `delegate_start(watch: true)`, child enters
    // `needsInput` (approval) first, then completes after approval -> parent receives WatchWake.
    let codex_child_tid = Arc::new(Mutex::new(Option::<String>::None));
    let codex_watch_id = Arc::new(Mutex::new(Option::<String>::None));
    let codex_wake_prompts = Arc::new(Mutex::new(Vec::<String>::new()));

    let codex_child_slot = Arc::clone(&codex_child_tid);
    let codex_watch_slot = Arc::clone(&codex_watch_id);
    let codex_wake_log = Arc::clone(&codex_wake_prompts);

    let codex_factory: CodexClientFactory = Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
        let child_slot = Arc::clone(&codex_child_slot);
        let watch_slot = Arc::clone(&codex_watch_slot);
        let wake_log = Arc::clone(&codex_wake_log);

        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let mut thread_seq = 0usize;
            let mut parent_turn_seq = 0usize;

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
                            "result": { "userAgent": "mock-codex/m5", "codexHome": "C:\\mock" }
                        }),
                    ),
                    Some("initialized") => {}
                    Some("thread/start") => {
                        thread_seq += 1;
                        let ntid = if thread_seq == 1 {
                            "nat-codex-parent".to_string()
                        } else {
                            format!("nat-codex-child-{thread_seq}")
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
                        let input_text = msg["params"]["input"][0]["text"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        if ntid == "nat-codex-parent" {
                            parent_turn_seq += 1;
                            let turn_id = format!("turn-parent-{parent_turn_seq}");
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
                            if parent_turn_seq == 1 {
                                write_json_line(
                                    &mut s2c_write,
                                    json!({
                                        "id": "call-delegate-watch",
                                        "method": "item/tool/call",
                                        "params": {
                                            "threadId": "nat-codex-parent",
                                            "turnId": turn_id,
                                            "callId": "call-dw-1",
                                            "tool": "delegate_start",
                                            "arguments": {
                                                "request_id": "m5-01-codex-del",
                                                "prompt": "运行需审批的子任务",
                                                "harness": "codex",
                                                "watch": true,
                                                "watch_timeout_ms": 60000
                                            }
                                        }
                                    }),
                                );
                            } else {
                                // WatchWake turn!
                                wake_log.lock().unwrap().push(input_text);
                                write_json_line(
                                    &mut s2c_write,
                                    json!({
                                        "method": "turn/completed",
                                        "params": {
                                            "threadId": ntid,
                                            "turn": { "id": turn_id, "status": "completed", "items": [] }
                                        }
                                    }),
                                );
                            }
                        } else {
                            // Child thread: emit approval request (`needsInput`) and wait for reply!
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
                                    "id": "child-approval-1",
                                    "method": "item/commandExecution/requestApproval",
                                    "params": {
                                        "threadId": ntid,
                                        "turnId": turn_id,
                                        "itemId": "cmd-item-1",
                                        "command": "cargo test",
                                        "cwd": "D:\\m5-01-watch-ws",
                                        "reason": "run unit tests"
                                    }
                                }),
                            );
                        }
                    }
                    None if msg.get("id") == Some(&json!("call-delegate-watch")) => {
                        let text = msg["result"]["contentItems"][0]["text"].as_str().unwrap();
                        let parsed: Value = serde_json::from_str(text).unwrap();
                        *child_slot.lock().unwrap() = parsed["delegation"]["child_thread_id"]
                            .as_str()
                            .map(str::to_string);
                        *watch_slot.lock().unwrap() =
                            parsed["watch"]["id"].as_str().map(str::to_string);
                        // Finish parent's turn 1 so parent is idle while child is in needsInput!
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": "nat-codex-parent",
                                    "turn": { "id": "turn-parent-1", "status": "completed", "items": [] }
                                }
                            }),
                        );
                    }
                    None if msg.get("id") == Some(&json!("child-approval-1")) => {
                        // Approval granted -> finalize child assistant reply and complete turn.
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "method": "item/completed",
                                "params": {
                                    "threadId": "nat-codex-child-2",
                                    "turnId": "turn-nat-codex-child-2",
                                    "item": {
                                        "type": "agentMessage",
                                        "id": "codex-child-final",
                                        "text": "CODEX_SECRET_BODY_DO_NOT_INLINE"
                                    }
                                }
                            }),
                        );
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": "nat-codex-child-2",
                                    "turn": { "id": "turn-nat-codex-child-2", "status": "completed", "items": [] }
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

    // --- 2. Pi mock: parent uses real `workbench-cli.exe delegate start --watch` + `thread watches`,
    // child completes -> parent receives WatchWake with native Pi acceptance evidence!
    let pi_spawn_seq = Arc::new(AtomicUsize::new(0));
    let pi_parent_wakes = Arc::new(Mutex::new(Vec::<String>::new()));
    let pi_cli_watch_id = Arc::new(Mutex::new(Option::<String>::None));
    let pi_cli_listed_count = Arc::new(AtomicUsize::new(0));
    let pi_sessions_root = pi_sessions_dir.clone();
    let pi_wakes_ref = Arc::clone(&pi_parent_wakes);
    let pi_watch_ref = Arc::clone(&pi_cli_watch_id);
    let pi_listed_ref = Arc::clone(&pi_cli_listed_count);

    let pi_factory: PiClientFactory = Arc::new(move |req: &PiSessionLaunchRequest| {
        let idx = pi_spawn_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let sid = format!("pi-m5-sess-{idx}");
        let sfile = pi_sessions_root.join(format!("{sid}.jsonl"));
        write_valid_pi_jsonl_v3(&sfile, &sid, r"D:\m5-01-watch-ws");
        let pipe_name = env_lookup(&req.env, ENV_SB_CONTROL_PIPE).unwrap();
        let token = env_lookup(&req.env, ENV_SB_SESSION_TOKEN).unwrap();

        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
        let sfile_str = sfile.to_string_lossy().into_owned();
        let wakes_log = Arc::clone(&pi_wakes_ref);
        let watch_slot = Arc::clone(&pi_watch_ref);
        let listed_cnt = Arc::clone(&pi_listed_ref);

        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let mut prompt_count = 0usize;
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
                            "data": { "sessionId": sid, "sessionFile": sfile_str, "isStreaming": false }
                        }),
                    ),
                    "prompt" => {
                        prompt_count += 1;
                        let text = msg["message"].as_str().unwrap_or("").to_string();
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
                        if idx == 1 && prompt_count == 1 {
                            let p = pipe_name.clone();
                            let t = token.clone();
                            let ws = Arc::clone(&watch_slot);
                            let lc = Arc::clone(&listed_cnt);
                            thread::spawn(move || {
                                let (code, out, stderr) = run_workbench_cli(
                                    &p,
                                    &t,
                                    &[
                                        "--format",
                                        "compact",
                                        "delegate",
                                        "start",
                                        "--request-id",
                                        "m5-01-pi-del",
                                        "--prompt",
                                        "Pi 子任务执行",
                                        "--harness",
                                        "pi",
                                        "--watch",
                                    ],
                                );
                                assert_eq!(code, 0, "cli delegate start --watch failed: {out} {stderr}");
                                let wid = out["watch"]["id"].as_str().unwrap().to_string();
                                *ws.lock().unwrap() = Some(wid);

                                let (wcode, wout, _) = run_workbench_cli(
                                    &p,
                                    &t,
                                    &["--format", "compact", "thread", "watches", "--include-terminal"],
                                );
                                assert_eq!(wcode, 0);
                                lc.store(
                                    wout["watches"].as_array().map_or(0, Vec::len),
                                    Ordering::SeqCst,
                                );
                            })
                            .join()
                            .unwrap();
                        } else if idx == 1 {
                            wakes_log.lock().unwrap().push(text);
                        } else {
                            write_json_line(
                                &mut s2c_write,
                                json!({
                                    "type": "message_end",
                                    "message": {
                                        "id": "pi-child-done",
                                        "role": "assistant",
                                        "content": [{ "type": "text", "text": "PI_CHILD_DONE" }]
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
                        json!({ "type": "response", "id": id, "command": cmd, "success": true, "data": {} }),
                    ),
                }
            }
        });
        Ok(PiClient::from_io(s2c_read, c2s_write))
    });

    // --- 3. agy mock: child spawns a finite detached background task (`agy-m5-child/task-1`)
    // and foreground prompt finishes while Gate-4 is NOT settled!
    let agy_spawn_seq = Arc::new(AtomicUsize::new(0));
    let agy_parent_wakes = Arc::new(Mutex::new(Vec::<String>::new()));
    let agy_home_for_mock = agy_home.clone();
    let agy_wakes_ref = Arc::clone(&agy_parent_wakes);

    let agy_factory: AgyClientFactory = Arc::new(move |_req: &AgySessionLaunchRequest| {
        let idx = agy_spawn_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let sid = if idx == 1 {
            "agy-m5-parent".to_string()
        } else {
            "agy-m5-child".to_string()
        };
        if idx == 2 {
            // Native agy DB reports RUNNING while child executes detached task.
            set_agy_native_status(&agy_home_for_mock, &sid, Some("CASCADE_RUN_STATUS_RUNNING"));
        } else {
            set_agy_native_status(&agy_home_for_mock, &sid, Some("CASCADE_RUN_STATUS_IDLE"));
        }
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
        let wakes_log = Arc::clone(&agy_wakes_ref);

        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let mut prompt_seq = 0usize;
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
                            "result": { "protocolVersion": 1, "agentCapabilities": { "loadSession": true } }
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
                        prompt_seq += 1;
                        let text = msg["params"]["prompt"][0]["text"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        if idx == 1 {
                            if prompt_seq >= 2 {
                                wakes_log.lock().unwrap().push(text);
                            }
                            write_json_line(
                                &mut s2c_write,
                                json!({ "jsonrpc": "2.0", "id": id, "result": { "stopReason": "end_turn" } }),
                            );
                        } else {
                            // Emit a finite detached `run_command` tool call and finish foreground turn!
                            write_json_line(
                                &mut s2c_write,
                                json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": sid,
                                        "update": {
                                            "sessionUpdate": "tool_call",
                                            "toolCallId": "tc-bg-1",
                                            "title": "run_command",
                                            "kind": "execute",
                                            "status": "in_progress",
                                            "rawInput": { "CommandLine": "cargo build", "IsDaemon": false }
                                        }
                                    }
                                }),
                            );
                            write_json_line(
                                &mut s2c_write,
                                json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": sid,
                                        "update": {
                                            "sessionUpdate": "tool_call_update",
                                            "toolCallId": "tc-bg-1",
                                            "status": "completed",
                                            "rawOutput": {
                                                "output": "Tool is running as a background task with task id: agy-m5-child/task-1\n"
                                            }
                                        }
                                    }
                                }),
                            );
                            write_json_line(
                                &mut s2c_write,
                                json!({ "jsonrpc": "2.0", "id": id, "result": { "stopReason": "end_turn" } }),
                            );
                        }
                    }
                    _ => {}
                }
            }
        });
        Ok(AgyClient::from_io(s2c_read, c2s_write))
    });

    let cfg = CoreRuntimeConfig::default()
        .with_agy_native_home(Some(agy_home.clone()))
        .with_agy_wake_poll_interval(Duration::from_millis(30))
        .with_agy_wake_expect_timeout(Duration::from_secs(30))
        .with_pi_idle_reclaim_timeout(None)
        .with_agy_idle_reclaim_timeout(None)
        .with_control_pipe(true);
    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        cfg,
        Some(codex_factory),
        Some(pi_factory),
        Some(agy_factory),
    );
    let mut guard = EventSeqGuard::new();

    // === Part A: Codex `needsInput` MUST NOT consume watch; settles only on terminal completion ===
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "启动 Codex 委派并观察".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::user(None, 0),
            references: Vec::new(),
        })
        .unwrap();

    // Wait for child's approval interaction (`needsInput`).
    let (child_tid_ev, approval_id) = match wait_for_event(
        &handle,
        &mut guard,
        Duration::from_secs(5),
        |ev| matches!(ev, CoreEvent::InteractionRequested { .. }),
    ) {
        CoreEvent::InteractionRequested { updated_thread, .. } => {
            let iid = updated_thread
                .pending_interactions
                .first()
                .expect("pending interaction id")
                .id
                .clone();
            (updated_thread.id, iid)
        }
        _ => unreachable!(),
    };
    assert_eq!(
        codex_child_tid.lock().unwrap().as_deref(),
        Some(child_tid_ev.as_str())
    );
    let codex_wid = codex_watch_id
        .lock()
        .unwrap()
        .clone()
        .expect("Codex delegate_start(watch=true) must return watch id");

    // Even after parent finishes turn 1 and sits idle, child is in `needsInput` -> watch MUST stay Armed!
    thread::sleep(Duration::from_millis(180));
    let w_during_needs_input = handle
        .control()
        .get_watch(&codex_wid)
        .unwrap()
        .expect("watch exists");
    assert_eq!(
        w_during_needs_input.state,
        WatchState::Armed,
        "needsInput MUST NEVER consume a Watch"
    );
    assert!(codex_wake_prompts.lock().unwrap().is_empty());

    // Approve child interaction -> child completes -> watch settles & wakes parent with Codex native acceptance!
    handle
        .try_send(UiCommand::ResolveApproval {
            thread_id: child_tid_ev.clone(),
            interaction_id: approval_id,
            approved: true,
            note: None,
        })
        .unwrap();
    wait_until(Duration::from_secs(5), || {
        handle
            .control()
            .get_watch(&codex_wid)
            .ok()
            .flatten()
            .is_some_and(|w| w.state == WatchState::Delivered)
    });
    let delivered_codex = handle.control().get_watch(&codex_wid).unwrap().unwrap();
    assert_eq!(
        delivered_codex.terminal_outcome,
        Some(WatchTerminalOutcome::Succeeded)
    );
    assert!(delivered_codex.result_cursor_seq.is_some());
    assert!(matches!(
        delivered_codex.delivery_acceptance,
        Some(NativeAcceptanceEvidence::Codex { .. })
    ));
    let wakes = codex_wake_prompts.lock().unwrap().clone();
    assert_eq!(wakes.len(), 1);
    assert!(wakes[0].contains(&format!("thread://{child_tid_ev}")));
    assert!(!wakes[0].contains("CODEX_SECRET_BODY_DO_NOT_INLINE"));

    // === Part B: Pi `workbench-cli.exe delegate start --watch` + `thread watches` -> Delivered ===
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "启动 Pi 委派并观察".into(),
            harness: HarnessKind::Pi,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::user(None, 0),
            references: Vec::new(),
        })
        .unwrap();
    wait_until(Duration::from_secs(8), || {
        pi_cli_watch_id
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|wid| handle.control().get_watch(wid).ok().flatten())
            .is_some_and(|w| w.state == WatchState::Delivered)
    });
    assert!(pi_cli_listed_count.load(Ordering::SeqCst) >= 1);
    let pi_wid = pi_cli_watch_id.lock().unwrap().clone().unwrap();
    let delivered_pi = handle.control().get_watch(&pi_wid).unwrap().unwrap();
    assert_eq!(
        delivered_pi.expires_at_ms, LIFECYCLE_BOUND_WATCH_EXPIRES_AT_MS,
        "delegate start --watch without --watch-timeout-ms must register a lifecycle-bound watch"
    );
    assert!(matches!(
        delivered_pi.delivery_acceptance,
        Some(NativeAcceptanceEvidence::Pi { .. })
    ));
    assert_eq!(pi_parent_wakes.lock().unwrap().len(), 1);

    // === Part C: agy Gate-4 guard (detached task + Unknown + wake window -> Armed; Idle + zero -> Delivered) ===
    handle
        .try_send(UiCommand::CreateThread {
            workspace_id: ws_id.clone(),
            title: "agy 父会话".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    let agy_parent_tid = match wait_for_event(&handle, &mut guard, Duration::from_secs(3), |ev| {
        matches!(ev, CoreEvent::ThreadCreated { thread, .. } if thread.title == "agy 父会话")
    }) {
        CoreEvent::ThreadCreated { thread, .. } => thread.id,
        _ => unreachable!(),
    };
    handle
        .try_send(UiCommand::CreateThread {
            workspace_id: ws_id.clone(),
            title: "agy 子会话".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    let agy_child_tid = match wait_for_event(&handle, &mut guard, Duration::from_secs(3), |ev| {
        matches!(ev, CoreEvent::ThreadCreated { thread, .. } if thread.title == "agy 子会话")
    }) {
        CoreEvent::ThreadCreated { thread, .. } => thread.id,
        _ => unreachable!(),
    };

    // Prime agy parent first so parent is idx=1 (`agy-m5-parent`) and idle.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(agy_parent_tid.clone()),
            content: "初始化 agy 父会话".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::user(Some(&agy_parent_tid), 0),
            references: Vec::new(),
        })
        .unwrap();
    wait_for_event(&handle, &mut guard, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            CoreEvent::ThreadStateUpdated { thread_id, state: ThreadRunState::Completed, .. }
            if thread_id == &agy_parent_tid
        )
    });

    // Register Watch on agy child before dispatching child prompt.
    let agy_watch = handle
        .control()
        .register_watch(RegisterWatchRequest {
            delegation_request_id: None,
            target_thread_id: agy_child_tid.clone(),
            target_host_id: None,
            notify_thread_id: agy_parent_tid.clone(),
            timeout_ms: Some(60_000),
        })
        .unwrap()
        .record()
        .clone();
    assert_eq!(agy_watch.state, WatchState::Armed);

    // Run agy child prompt -> foreground ends with 1 detached background task & native RUNNING.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(agy_child_tid.clone()),
            content: "启动后台任务".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::Delegation {
                request_id: "m5-01-agy-del".into(),
                parent_thread_id: agy_parent_tid.clone(),
            },
            references: Vec::new(),
        })
        .unwrap();

    // Wait for foreground to finish and enter background listening.
    wait_for_event(&handle, &mut guard, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            CoreEvent::AgyBackgroundStatusUpdated { thread_id, status }
            if thread_id == &agy_child_tid && status.detached_task_count == 1
        )
    });
    thread::sleep(Duration::from_millis(120));
    assert_eq!(
        handle.control().get_watch(&agy_watch.id).unwrap().unwrap().state,
        WatchState::Armed,
        "agy foreground completion with active detached task MUST keep watch Armed"
    );

    // Settle detached task in transcript.jsonl AND drop native status row (making status Unknown!).
    // Gate-4 still blocks because wake window is observing & native status is Unknown!
    set_agy_native_status(&agy_home, "agy-m5-child", None);
    write_agy_native_transcript(
        &agy_home,
        "agy-m5-child",
        &[json!({
            "step_index": 5,
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "content": "[Message] sender=agy-m5-child/task-1 Task id \"agy-m5-child/task-1\" finished with result: Command exited with code 0."
        })],
    );
    thread::sleep(Duration::from_millis(150));
    assert_eq!(
        handle.control().get_watch(&agy_watch.id).unwrap().unwrap().state,
        WatchState::Armed,
        "agy with Unknown native status / active wake window MUST keep watch Armed"
    );

    // Now publish autonomous wake reply AND confirm CASCADE_RUN_STATUS_IDLE -> Gate-4 == Known(0)!
    write_agy_native_transcript(
        &agy_home,
        "agy-m5-child",
        &[
            json!({
                "step_index": 5,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": "[Message] sender=agy-m5-child/task-1 Task id \"agy-m5-child/task-1\" finished with result: Command exited with code 0."
            }),
            json!({
                "step_index": 6,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "content": "后台构建已完成并通过。"
            }),
        ],
    );
    set_agy_native_status(&agy_home, "agy-m5-child", Some("CASCADE_RUN_STATUS_IDLE"));

    wait_until(Duration::from_secs(5), || {
        handle
            .control()
            .get_watch(&agy_watch.id)
            .ok()
            .flatten()
            .is_some_and(|w| w.state == WatchState::Delivered)
    });
    let delivered_agy = handle.control().get_watch(&agy_watch.id).unwrap().unwrap();
    assert_eq!(
        delivered_agy.terminal_outcome,
        Some(WatchTerminalOutcome::Succeeded)
    );
    assert!(matches!(
        delivered_agy.delivery_acceptance,
        Some(NativeAcceptanceEvidence::Agy { .. })
    ));
    let agy_wakes = agy_parent_wakes.lock().unwrap().clone();
    assert_eq!(agy_wakes.len(), 1);
    assert!(agy_wakes[0].contains(&format!("thread://{agy_child_tid}")));

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn m5_02_busy_parent_coalesced_watch_wake_zero_interference_and_unknown_acceptance_e2e() {
    let dir = temp_test_dir("m5-02-coalesce-wake");
    let db_path = dir.join("workbench.sqlite");
    let now = unix_epoch_ms();

    let (ws_id, parent_tid, child_a_tid, child_b_tid, other_focused_tid) = {
        let mut db = WorkbenchDb::open(&db_path).expect("open db");
        let ws = db
            .open_or_create_project(r"D:\m5-02-ws", now)
            .expect("create project");
        let p = db
            .create_thread(&ws.id, "父协调会话", HarnessKind::Codex, None, None, None, now)
            .unwrap();
        let a = db
            .create_thread(&ws.id, "子任务 A", HarnessKind::Codex, None, None, None, now)
            .unwrap();
        let b = db
            .create_thread(&ws.id, "子任务 B", HarnessKind::Codex, None, None, None, now)
            .unwrap();
        let o = db
            .create_thread(&ws.id, "用户当前聚焦会话", HarnessKind::Codex, None, None, None, now)
            .unwrap();
        // Save a user draft on parent thread that WatchWake MUST NEVER clear.
        db.save_draft_versioned(Some(&p.id), "父会话未发送草稿-保留", 3, "[]", now + 1)
            .unwrap();
        (ws.id, p.id, a.id, b.id, o.id)
    };

    // Mock Codex server with explicit barrier controlling when parent's turn 1 finishes.
    let (release_parent_tx, release_parent_rx) = flume::bounded::<()>(1);
    let release_parent_rx = Arc::new(Mutex::new(Some(release_parent_rx)));
    let parent_wake_payloads = Arc::new(Mutex::new(Vec::<String>::new()));
    let fail_first_wake_pre_dispatch = Arc::new(AtomicBool::new(true));

    let wake_log_ref = Arc::clone(&parent_wake_payloads);
    let fail_first_ref = Arc::clone(&fail_first_wake_pre_dispatch);
    let parent_rx_slot = Arc::clone(&release_parent_rx);

    let codex_factory: CodexClientFactory = Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
        let wake_log = Arc::clone(&wake_log_ref);
        let fail_first = Arc::clone(&fail_first_ref);
        let rx_opt = parent_rx_slot.lock().unwrap().take();

        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let mut thread_seq = 0usize;
            let mut parent_turn_seq = 0usize;

            loop {
                line.clear();
                if br.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let msg: Value = serde_json::from_str(line.trim()).unwrap();
                match msg.get("method").and_then(Value::as_str) {
                    Some("initialize") => write_json_line(
                        &mut s2c_write,
                        json!({ "id": msg["id"], "result": { "userAgent": "mock-codex/m5-02" } }),
                    ),
                    Some("initialized") => {}
                    Some("thread/start") => {
                        thread_seq += 1;
                        let ntid = match thread_seq {
                            1 => "nat-p".to_string(),
                            2 => "nat-a".to_string(),
                            _ => "nat-b".to_string(),
                        };
                        write_json_line(
                            &mut s2c_write,
                            json!({ "id": msg["id"], "result": { "thread": { "id": ntid }, "model": "gpt-6" } }),
                        );
                    }
                    Some("turn/start") => {
                        let ntid = msg["params"]["threadId"].as_str().unwrap().to_string();
                        let text = msg["params"]["input"][0]["text"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        if ntid == "nat-p" {
                            parent_turn_seq += 1;
                            if parent_turn_seq == 1 {
                                // Parent busy turn: stays open until `release_parent_tx` fires!
                                write_json_line(
                                    &mut s2c_write,
                                    json!({
                                        "id": msg["id"],
                                        "result": { "turn": { "id": "turn-p-busy", "status": "inProgress", "items": [] } }
                                    }),
                                );
                                write_json_line(
                                    &mut s2c_write,
                                    json!({
                                        "method": "turn/started",
                                        "params": {
                                            "threadId": "nat-p",
                                            "turn": { "id": "turn-p-busy", "status": "inProgress", "items": [] }
                                        }
                                    }),
                                );
                                if let Some(rx) = rx_opt.as_ref() {
                                    // Wait in helper thread so child thread/start + turn/start are NOT blocked!
                                    let _ = rx;
                                }
                            } else if fail_first.swap(false, Ordering::SeqCst) {
                                // Explicit JSON-RPC rejection BEFORE turn starts -> must revert to PendingDelivery and retry!
                                write_json_line(
                                    &mut s2c_write,
                                    json!({
                                        "id": msg["id"],
                                        "error": { "code": -32001, "message": "temporary pre-dispatch busy" }
                                    }),
                                );
                            } else {
                                // Retried wake accepted cleanly!
                                wake_log.lock().unwrap().push(text);
                                let tid = format!("turn-p-wake-{parent_turn_seq}");
                                write_json_line(
                                    &mut s2c_write,
                                    json!({
                                        "id": msg["id"],
                                        "result": { "turn": { "id": tid, "status": "inProgress", "items": [] } }
                                    }),
                                );
                                write_json_line(
                                    &mut s2c_write,
                                    json!({
                                        "method": "turn/started",
                                        "params": {
                                            "threadId": "nat-p",
                                            "turn": { "id": tid, "status": "inProgress", "items": [] }
                                        }
                                    }),
                                );
                                write_json_line(
                                    &mut s2c_write,
                                    json!({
                                        "method": "turn/completed",
                                        "params": {
                                            "threadId": "nat-p",
                                            "turn": { "id": tid, "status": "completed", "items": [] }
                                        }
                                    }),
                                );
                            }
                        } else if ntid == "nat-a" {
                            // Child A succeeds with sensitive full transcript body.
                            write_json_line(
                                &mut s2c_write,
                                json!({ "id": msg["id"], "result": { "turn": { "id": "turn-a", "status": "inProgress", "items": [] } } }),
                            );
                            write_json_line(
                                &mut s2c_write,
                                json!({
                                    "method": "item/completed",
                                    "params": {
                                        "threadId": "nat-a",
                                        "turnId": "turn-a",
                                        "item": { "type": "agentMessage", "id": "msg-a", "text": "FULL_CHILD_A_SECRET_TRANSCRIPT" }
                                    }
                                }),
                            );
                            write_json_line(
                                &mut s2c_write,
                                json!({
                                    "method": "turn/completed",
                                    "params": { "threadId": "nat-a", "turn": { "id": "turn-a", "status": "completed", "items": [] } }
                                }),
                            );
                        } else {
                            // Child B fails.
                            write_json_line(
                                &mut s2c_write,
                                json!({ "id": msg["id"], "result": { "turn": { "id": "turn-b", "status": "inProgress", "items": [] } } }),
                            );
                            write_json_line(
                                &mut s2c_write,
                                json!({
                                    "method": "turn/completed",
                                    "params": {
                                        "threadId": "nat-b",
                                        "turn": {
                                            "id": "turn-b",
                                            "status": "failed",
                                            "items": [],
                                            "error": { "message": "compile error in child B" }
                                        }
                                    }
                                }),
                            );
                            // Now wait for test signal to finish parent's busy turn!
                            if let Some(ref rx) = rx_opt {
                                let _ = rx.recv_timeout(Duration::from_secs(5));
                                write_json_line(
                                    &mut s2c_write,
                                    json!({
                                        "method": "turn/completed",
                                        "params": {
                                            "threadId": "nat-p",
                                            "turn": { "id": "turn-p-busy", "status": "completed", "items": [] }
                                        }
                                    }),
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
        });
        Ok(CodexClient::from_io(s2c_read, c2s_write, None))
    });

    let cfg = CoreRuntimeConfig::default().with_control_pipe(false);
    let handle = CoreRuntime::spawn_file_with_codex_factory(db_path.clone(), cfg, codex_factory);
    let mut guard = EventSeqGuard::new();

    // Register watches for Child A & Child B notifying Parent.
    let watch_a = handle
        .control()
        .register_watch(RegisterWatchRequest {
            delegation_request_id: None,
            target_thread_id: child_a_tid.clone(),
            target_host_id: None,
            notify_thread_id: parent_tid.clone(),
            timeout_ms: Some(60_000),
        })
        .unwrap()
        .record()
        .clone();
    let watch_b = handle
        .control()
        .register_watch(RegisterWatchRequest {
            delegation_request_id: None,
            target_thread_id: child_b_tid.clone(),
            target_host_id: None,
            notify_thread_id: parent_tid.clone(),
            timeout_ms: Some(60_000),
        })
        .unwrap()
        .record()
        .clone();

    // Start parent busy turn first.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(parent_tid.clone()),
            content: "父会话忙碌执行中".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::Delegation {
                request_id: "seed-p".into(),
                parent_thread_id: other_focused_tid.clone(),
            },
            references: Vec::new(),
        })
        .unwrap();
    wait_for_event(&handle, &mut guard, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            CoreEvent::ThreadStateUpdated { thread_id, state: ThreadRunState::Running { .. }, .. }
            if thread_id == &parent_tid
        )
    });

    // Run both Child A and Child B to completion while Parent is busy!
    for (ctid, msg) in [(&child_a_tid, "运行 A"), (&child_b_tid, "运行 B")] {
        handle
            .try_send(UiCommand::SubmitPrompt {
                workspace_id: ws_id.clone(),
                thread_id: Some(ctid.clone()),
                content: msg.into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::Delegation {
                    request_id: format!("del-{ctid}"),
                    parent_thread_id: parent_tid.clone(),
                },
                references: Vec::new(),
            })
            .unwrap();
    }

    // Wait until BOTH watches settle to PendingDelivery while parent is STILL busy!
    wait_until(Duration::from_secs(5), || {
        let wa = handle.control().get_watch(&watch_a.id).ok().flatten();
        let wb = handle.control().get_watch(&watch_b.id).ok().flatten();
        wa.is_some_and(|w| w.state == WatchState::PendingDelivery)
            && wb.is_some_and(|w| w.state == WatchState::PendingDelivery)
    });
    assert!(
        parent_wake_payloads.lock().unwrap().is_empty(),
        "busy parent MUST NOT receive wake before its active turn finishes"
    );

    // Release parent's busy turn -> first wake attempt hits explicit pre-dispatch JSON-RPC error,
    // reverts to PendingDelivery, and retries on next tick into a SINGLE coalesced WatchWake -> Delivered!
    let _ = release_parent_tx.send(());

    // Capture the PromptSubmitted(WatchWake) events and verify zero focus steal in WorkbenchStore.
    let mut ui_store = WorkbenchStore::empty_for_persistence();
    let db_snap = WorkbenchDb::open(&db_path)
        .unwrap()
        .load_initial_snapshot(20, now + 500)
        .unwrap();
    ui_store.apply_initial_snapshot(db_snap);
    ui_store.active_thread_id = Some(other_focused_tid.clone());

    let mut coalesced_watch_ids: Vec<String> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut both_delivered = false;
    while Instant::now() < deadline {
        while let Some(ev) = handle.recv_event_timeout(Duration::from_millis(20)) {
            assert!(guard.accept_seq(ev.seq));
            if let CoreEvent::PromptSubmitted {
                thread,
                user_item,
                created_new_thread,
                origin: SubmitOrigin::WatchWake { watch_ids },
            } = ev.event
            {
                coalesced_watch_ids = watch_ids.clone();
                ui_store.apply_prompt_submitted(
                    thread,
                    user_item,
                    created_new_thread,
                    &SubmitOrigin::WatchWake { watch_ids },
                );
            }
        }
        let wa = handle.control().get_watch(&watch_a.id).ok().flatten();
        let wb = handle.control().get_watch(&watch_b.id).ok().flatten();
        if wa.is_some_and(|w| w.state == WatchState::Delivered)
            && wb.is_some_and(|w| w.state == WatchState::Delivered)
        {
            both_delivered = true;
            // Drain any already-emitted events queued right behind the delivery.
            while let Some(ev) = handle.recv_event_timeout(Duration::from_millis(20)) {
                assert!(guard.accept_seq(ev.seq));
                if let CoreEvent::PromptSubmitted {
                    thread,
                    user_item,
                    created_new_thread,
                    origin: SubmitOrigin::WatchWake { watch_ids },
                } = ev.event
                {
                    coalesced_watch_ids = watch_ids.clone();
                    ui_store.apply_prompt_submitted(
                        thread,
                        user_item,
                        created_new_thread,
                        &SubmitOrigin::WatchWake { watch_ids },
                    );
                }
            }
            break;
        }
    }
    assert!(both_delivered, "both watches must reach Delivered");

    assert_eq!(
        coalesced_watch_ids.len(),
        2,
        "both settled child watches must be coalesced into ONE WatchWake submission"
    );
    assert!(coalesced_watch_ids.contains(&watch_a.id));
    assert!(coalesced_watch_ids.contains(&watch_b.id));
    assert_eq!(
        ui_store.active_thread_id.as_deref(),
        Some(other_focused_tid.as_str()),
        "WatchWake MUST NOT steal active thread focus"
    );

    // Check accepted wake message content: both URIs + outcomes, zero full transcript leak.
    let wakes = parent_wake_payloads.lock().unwrap().clone();
    assert_eq!(wakes.len(), 1, "only one accepted coalesced wake turn");
    assert!(wakes[0].contains(&format!("thread://{child_a_tid}")));
    assert!(wakes[0].contains("succeeded"));
    assert!(wakes[0].contains(&format!("thread://{child_b_tid}")));
    assert!(wakes[0].contains("failed"));
    assert!(!wakes[0].contains("FULL_CHILD_A_SECRET_TRANSCRIPT"));

    // Both watches persisted Delivered + NativeAcceptanceEvidence::Codex + delivered_at_ms.
    let final_a = handle.control().get_watch(&watch_a.id).unwrap().unwrap();
    let final_b = handle.control().get_watch(&watch_b.id).unwrap().unwrap();
    assert_eq!(final_a.state, WatchState::Delivered);
    assert_eq!(final_b.state, WatchState::Delivered);
    assert!(final_a.delivered_at_ms.is_some());
    assert!(matches!(
        final_a.delivery_acceptance,
        Some(NativeAcceptanceEvidence::Codex { .. })
    ));
    assert_eq!(final_a.delivery_acceptance, final_b.delivery_acceptance);

    // Parent user draft in SQLite remained completely untouched!
    let saved_draft = WorkbenchDb::open(&db_path)
        .unwrap()
        .load_draft(Some(&parent_tid))
        .unwrap()
        .expect("parent user draft must survive WatchWake");
    assert_eq!(saved_draft.text, "父会话未发送草稿-保留");
    assert_eq!(saved_draft.version, 3);

    handle.shutdown();

    // === Part B: Unknown acceptance (disconnect mid-turn/start) -> Undeliverable & NEVER resent ===
    let unknown_db_path = dir.join("unknown_acceptance.sqlite");
    let (u_parent, u_child, u_watch_id) = {
        let mut db = WorkbenchDb::open(&unknown_db_path).unwrap();
        let ws = db.open_or_create_project(r"D:\m5-02-unk", now).unwrap();
        let p = db
            .create_thread(&ws.id, "断连父会话", HarnessKind::Codex, None, None, None, now)
            .unwrap();
        let c = db
            .create_thread(&ws.id, "已完成子会话", HarnessKind::Codex, None, None, None, now)
            .unwrap();
        let w = register_watch(
            &mut db,
            &RegisterWatchRequest {
                delegation_request_id: None,
                target_thread_id: c.id.clone(),
                target_host_id: None,
                notify_thread_id: p.id.clone(),
                timeout_ms: Some(60_000),
            },
            Some(&InitialTerminalSnapshot {
                outcome: WatchTerminalOutcome::Succeeded,
                result_cursor_seq: Some(1),
                failure_reason: None,
            }),
            now,
        )
        .unwrap()
        .record()
        .clone();
        (p.id, c.id, w.id)
    };
    let _ = (u_parent, u_child);

    let turn_start_attempts = Arc::new(AtomicUsize::new(0));
    let attempts_ref = Arc::clone(&turn_start_attempts);
    let drop_factory: CodexClientFactory = Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
        let attempts = Arc::clone(&attempts_ref);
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
                        json!({ "id": msg["id"], "result": { "userAgent": "mock-drop" } }),
                    ),
                    Some("initialized") => {}
                    Some("thread/start") => write_json_line(
                        &mut s2c_write,
                        json!({ "id": msg["id"], "result": { "thread": { "id": "nat-drop-p" }, "model": "gpt-6" } }),
                    ),
                    Some("turn/start") => {
                        attempts.fetch_add(1, Ordering::SeqCst);
                        // Drop connection abruptly WITHOUT replying -> unknown acceptance!
                        break;
                    }
                    _ => {}
                }
            }
        });
        Ok(CodexClient::from_io(s2c_read, c2s_write, None))
    });

    let u_handle = CoreRuntime::spawn_file_with_codex_factory(
        unknown_db_path.clone(),
        CoreRuntimeConfig::default().with_control_pipe(false),
        drop_factory,
    );
    wait_until(Duration::from_secs(5), || {
        u_handle
            .control()
            .get_watch(&u_watch_id)
            .ok()
            .flatten()
            .is_some_and(|w| w.state == WatchState::Undeliverable)
    });
    // Wait several timer ticks to prove ZERO blind re-send!
    thread::sleep(Duration::from_millis(350));
    assert_eq!(
        turn_start_attempts.load(Ordering::SeqCst),
        1,
        "unknown acceptance MUST NEVER blindly re-send WatchWake"
    );
    let unk = u_handle.control().get_watch(&u_watch_id).unwrap().unwrap();
    assert_eq!(unk.state, WatchState::Undeliverable);
    assert!(unk.failure_reason.is_some());

    u_handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(windows)]
#[test]
fn m5_03_crash_restart_recovery_timeout_and_cancel_cleanup_e2e() {
    let dir = temp_test_dir("m5-03-recovery-cancel");
    let db_path = dir.join("workbench.sqlite");
    let pi_sessions_dir = dir.join("pi-sessions");
    std::fs::create_dir_all(&pi_sessions_dir).unwrap();
    let now = unix_epoch_ms();

    // Seed pre-crash SQLite state covering all startup reconciliation paths:
    // - w_done (Armed, child Completed) -> promoted to PendingDelivery & coalesced-delivered on boot
    // - w_pending (PendingDelivery) -> coalesced-delivered with w_done on boot
    // - w_delivering (Delivering across crash) -> Undeliverable (zero duplicate send)
    // - w_running (Armed, child Running without terminal) -> Cancelled(Interrupted)
    // - w_expired (Armed, expires_at_ms in past) -> TimedOut
    let (
        ws_id,
        parent_tid,
        w_done_id,
        w_pending_id,
        w_delivering_id,
        w_running_id,
        w_expired_id,
        child_stop_tid,
        child_cli_cancel_tid,
        child_live_timeout_tid,
    ) = {
        let mut db = WorkbenchDb::open(&db_path).expect("open db");
        let ws = db.open_or_create_project(r"D:\m5-03-ws", now).unwrap();
        let parent = db
            .create_thread(&ws.id, "重启恢复父会话", HarnessKind::Codex, None, None, None, now)
            .unwrap();
        let c_done = db
            .create_thread(&ws.id, "崩溃前已终态子任务", HarnessKind::Codex, None, None, None, now)
            .unwrap();
        let c_pending = db
            .create_thread(&ws.id, "崩溃前待送达子任务", HarnessKind::Codex, None, None, None, now)
            .unwrap();
        let c_deliv = db
            .create_thread(&ws.id, "派发中崩溃子任务", HarnessKind::Codex, None, None, None, now)
            .unwrap();
        let c_run = db
            .create_thread(&ws.id, "重启中断子任务", HarnessKind::Pi, None, None, None, now)
            .unwrap();
        let c_exp = db
            .create_thread(&ws.id, "已过期子任务", HarnessKind::Agy, None, None, None, now)
            .unwrap();
        let c_stop = db
            .create_thread(&ws.id, "UI停止取消子任务", HarnessKind::Codex, None, None, None, now)
            .unwrap();
        let c_cli_cancel = db
            .create_thread(&ws.id, "CLI取消子任务", HarnessKind::Pi, None, None, None, now)
            .unwrap();
        let c_timeout = db
            .create_thread(&ws.id, "运行期超时子任务", HarnessKind::Codex, None, None, None, now)
            .unwrap();

        // c_done has committed reply & Completed state.
        db.append_transcript_item(
            &c_done.id,
            &TranscriptItem::assistant("done-msg", "ok", "刚刚", false),
            now - 5_000,
        )
        .unwrap();
        db.update_thread_state_and_metrics(
            &c_done.id,
            &ThreadRunState::Completed,
            &TurnMetrics::empty(),
            now - 4_000,
        )
        .unwrap();
        let w_done = register_watch(
            &mut db,
            &RegisterWatchRequest {
                delegation_request_id: None,
                target_thread_id: c_done.id.clone(),
                target_host_id: None,
                notify_thread_id: parent.id.clone(),
                timeout_ms: Some(120_000),
            },
            None,
            now - 10_000,
        )
        .unwrap()
        .record()
        .id
        .clone();

        // w_delivering claimed into Delivering prior to crash.
        let w_deliv = register_watch(
            &mut db,
            &RegisterWatchRequest {
                delegation_request_id: None,
                target_thread_id: c_deliv.id.clone(),
                target_host_id: None,
                notify_thread_id: parent.id.clone(),
                timeout_ms: Some(120_000),
            },
            Some(&InitialTerminalSnapshot {
                outcome: WatchTerminalOutcome::Succeeded,
                result_cursor_seq: Some(1),
                failure_reason: None,
            }),
            now - 9_000,
        )
        .unwrap()
        .record()
        .id
        .clone();
        let claimed = claim_pending_watches_for_parent(&mut db, &parent.id, now - 8_000).unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].id, w_deliv);

        // w_pending remains PendingDelivery on disk.
        let w_pending = register_watch(
            &mut db,
            &RegisterWatchRequest {
                delegation_request_id: None,
                target_thread_id: c_pending.id.clone(),
                target_host_id: None,
                notify_thread_id: parent.id.clone(),
                timeout_ms: Some(120_000),
            },
            Some(&InitialTerminalSnapshot {
                outcome: WatchTerminalOutcome::Failed,
                result_cursor_seq: Some(2),
                failure_reason: Some("prior failure".into()),
            }),
            now - 7_000,
        )
        .unwrap()
        .record()
        .id
        .clone();

        // c_run left in Running state before crash.
        db.update_thread_state_and_metrics(
            &c_run.id,
            &ThreadRunState::Running {
                action_summary: "running before crash".into(),
            },
            &TurnMetrics::empty(),
            now - 6_000,
        )
        .unwrap();
        let w_run = register_watch(
            &mut db,
            &RegisterWatchRequest {
                delegation_request_id: None,
                target_thread_id: c_run.id.clone(),
                target_host_id: None,
                notify_thread_id: parent.id.clone(),
                timeout_ms: Some(120_000),
            },
            None,
            now - 6_500,
        )
        .unwrap()
        .record()
        .id
        .clone();

        // w_expired already past expires_at_ms.
        let w_exp = register_watch(
            &mut db,
            &RegisterWatchRequest {
                delegation_request_id: None,
                target_thread_id: c_exp.id.clone(),
                target_host_id: None,
                notify_thread_id: parent.id.clone(),
                timeout_ms: Some(1_000),
            },
            None,
            now - 30_000,
        )
        .unwrap()
        .record()
        .id
        .clone();

        (
            ws.id,
            parent.id,
            w_done,
            w_pending,
            w_deliv,
            w_run,
            w_exp,
            c_stop.id,
            c_cli_cancel.id,
            c_timeout.id,
        )
    };

    let wake_messages = Arc::new(Mutex::new(Vec::<String>::new()));
    let wake_log_ref = Arc::clone(&wake_messages);

    let codex_factory: CodexClientFactory = Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
        let wake_log = Arc::clone(&wake_log_ref);

        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let mut turn_seq = 0usize;
            loop {
                line.clear();
                if br.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let msg: Value = serde_json::from_str(line.trim()).unwrap();
                match msg.get("method").and_then(Value::as_str) {
                    Some("initialize") => write_json_line(
                        &mut s2c_write,
                        json!({ "id": msg["id"], "result": { "userAgent": "mock-codex/m5-03" } }),
                    ),
                    Some("initialized") => {}
                    Some("thread/start") => write_json_line(
                        &mut s2c_write,
                        json!({ "id": msg["id"], "result": { "thread": { "id": "nat-m503-p" }, "model": "gpt-6" } }),
                    ),
                    Some("turn/start") => {
                        turn_seq += 1;
                        let ntid = msg["params"]["threadId"].as_str().unwrap().to_string();
                        let text = msg["params"]["input"][0]["text"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        wake_log.lock().unwrap().push(text);
                        let turn_id = format!("turn-m503-{turn_seq}");
                        write_json_line(
                            &mut s2c_write,
                            json!({ "id": msg["id"], "result": { "turn": { "id": turn_id, "status": "inProgress", "items": [] } } }),
                        );
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "method": "turn/completed",
                                "params": { "threadId": ntid, "turn": { "id": turn_id, "status": "completed", "items": [] } }
                            }),
                        );
                    }
                    _ => {}
                }
            }
        });
        Ok(CodexClient::from_io(s2c_read, c2s_write, None))
    });

    // Pi factory captures pipe credentials for testing `workbench-cli thread watch` + `thread cancel`.
    let pi_creds = Arc::new(Mutex::new(Option::<(String, String)>::None));
    let pi_creds_ref = Arc::clone(&pi_creds);
    let pi_sessions_root = pi_sessions_dir.clone();
    let pi_factory: PiClientFactory = Arc::new(move |req: &PiSessionLaunchRequest| {
        let sid = "pi-m503-sess".to_string();
        let sfile = pi_sessions_root.join(format!("{sid}.jsonl"));
        write_valid_pi_jsonl_v3(&sfile, &sid, r"D:\m5-03-ws");
        let pipe_name = env_lookup(&req.env, ENV_SB_CONTROL_PIPE).unwrap();
        let token = env_lookup(&req.env, ENV_SB_SESSION_TOKEN).unwrap();
        *pi_creds_ref.lock().unwrap() = Some((pipe_name, token));

        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
        let sfile_str = sfile.to_string_lossy().into_owned();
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
                            "data": { "sessionId": sid, "sessionFile": sfile_str, "isStreaming": false }
                        }),
                    ),
                    "prompt" => {
                        write_json_line(
                            &mut s2c_write,
                            json!({ "type": "response", "id": id, "command": "prompt", "success": true, "data": {} }),
                        );
                        // Stay running until `abort` arrives so `thread watch` observes an active turn
                        // and `thread cancel` exercises real cancellation + undelivered watch cleanup.
                        write_json_line(&mut s2c_write, json!({ "type": "agent_start" }));
                    }
                    "abort" => {
                        write_json_line(
                            &mut s2c_write,
                            json!({ "type": "response", "id": id, "command": "abort", "success": true, "data": {} }),
                        );
                        write_json_line(
                            &mut s2c_write,
                            json!({ "type": "agent_end", "stopReason": "aborted", "messages": [] }),
                        );
                    }
                    _ => write_json_line(
                        &mut s2c_write,
                        json!({ "type": "response", "id": id, "command": cmd, "success": true, "data": {} }),
                    ),
                }
            }
        });
        Ok(PiClient::from_io(s2c_read, c2s_write))
    });

    // Boot fresh CoreRuntime against the crashed SQLite DB -> triggers `reconcile_watches_on_startup`.
    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default()
            .with_pi_idle_reclaim_timeout(None)
            .with_control_pipe(true),
        Some(codex_factory),
        Some(pi_factory),
        None,
    );

    // 1. Verify startup reconciliation outcomes:
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let a = handle.control().get_watch(&w_done_id).ok().flatten();
        let b = handle.control().get_watch(&w_pending_id).ok().flatten();
        if a.is_some_and(|w| w.state == WatchState::Delivered)
            && b.is_some_and(|w| w.state == WatchState::Delivered)
        {
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    let a_now = handle.control().get_watch(&w_done_id).unwrap();
    let b_now = handle.control().get_watch(&w_pending_id).unwrap();
    let all_now = handle
        .control()
        .list_watches(WatchListFilter {
            include_terminal: true,
            ..Default::default()
        })
        .unwrap();
    assert!(
        a_now.as_ref().is_some_and(|w| w.state == WatchState::Delivered)
            && b_now.as_ref().is_some_and(|w| w.state == WatchState::Delivered),
        "startup watches did not deliver: w_done={a_now:?}, w_pending={b_now:?}, all={all_now:?}, wakes={:?}",
        wake_messages.lock().unwrap()
    );

    let rec_deliv = handle.control().get_watch(&w_delivering_id).unwrap().unwrap();
    assert_eq!(rec_deliv.state, WatchState::Undeliverable);

    let rec_run = handle.control().get_watch(&w_running_id).unwrap().unwrap();
    assert_eq!(rec_run.state, WatchState::Cancelled);
    assert_eq!(
        rec_run.terminal_outcome,
        Some(WatchTerminalOutcome::Interrupted)
    );

    let rec_exp = handle.control().get_watch(&w_expired_id).unwrap().unwrap();
    assert_eq!(rec_exp.state, WatchState::TimedOut);

    // Only ONE coalesced wake was sent on boot (covering w_done + w_pending, NEVER w_delivering!).
    assert_eq!(wake_messages.lock().unwrap().len(), 1);

    // 2. Live timeout expiry via timer tick:
    let w_live_timeout = handle
        .control()
        .register_watch(RegisterWatchRequest {
            delegation_request_id: None,
            target_thread_id: child_live_timeout_tid.clone(),
            target_host_id: None,
            notify_thread_id: parent_tid.clone(),
            timeout_ms: Some(150),
        })
        .unwrap()
        .record()
        .clone();
    assert_eq!(w_live_timeout.state, WatchState::Armed);
    wait_until(Duration::from_secs(3), || {
        handle
            .control()
            .get_watch(&w_live_timeout.id)
            .ok()
            .flatten()
            .is_some_and(|w| w.state == WatchState::TimedOut)
    });

    // 3. Active `UiCommand::StopTurn` immediately cancels undelivered Watch and prevents wake:
    let w_stop = handle
        .control()
        .register_watch(RegisterWatchRequest {
            delegation_request_id: None,
            target_thread_id: child_stop_tid.clone(),
            target_host_id: None,
            notify_thread_id: parent_tid.clone(),
            timeout_ms: Some(60_000),
        })
        .unwrap()
        .record()
        .clone();
    handle
        .try_send(UiCommand::StopTurn {
            thread_id: child_stop_tid.clone(),
        })
        .unwrap();
    wait_until(Duration::from_secs(3), || {
        handle
            .control()
            .get_watch(&w_stop.id)
            .ok()
            .flatten()
            .is_some_and(|w| w.state == WatchState::Cancelled)
    });

    // 4. Active `workbench-cli.exe thread watch` -> `thread cancel` immediately cancels watch!
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: Some(child_cli_cancel_tid.clone()),
            content: "启动 Pi 会话以签发管道凭据".into(),
            harness: HarnessKind::Pi,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::user(Some(&child_cli_cancel_tid), 0),
            references: Vec::new(),
        })
        .unwrap();
    wait_until(Duration::from_secs(3), || pi_creds.lock().unwrap().is_some());
    let (pipe_name, token) = pi_creds.lock().unwrap().clone().unwrap();

    // Register a watch observing `child_cli_cancel_tid` (notifying `parent_tid`) via CLI `thread watch`.
    let (code, watch_out, stderr) = run_workbench_cli(
        &pipe_name,
        &token,
        &[
            "--format",
            "compact",
            "thread",
            "watch",
            "--thread-id",
            &format!("thread://{child_cli_cancel_tid}"),
            "--notify-thread-id",
            &parent_tid,
            "--watch-timeout-ms",
            "60000",
        ],
    );
    assert_eq!(code, 0, "cli thread watch failed: {watch_out} {stderr}");
    let cli_watch_id = watch_out["watch"]["id"].as_str().unwrap().to_string();

    // Cancel target via CLI `thread cancel --thread-id <child_cli_cancel_tid>`.
    let (cancel_code, cancel_out, cancel_stderr) = run_workbench_cli(
        &pipe_name,
        &token,
        &[
            "--format",
            "compact",
            "thread",
            "cancel",
            "--thread-id",
            &child_cli_cancel_tid,
            "--reason",
            "cli cancelled target",
        ],
    );
    assert_eq!(
        cancel_code, 0,
        "cli thread cancel failed: {cancel_out} {cancel_stderr}"
    );

    let after_cancel: WatchRecord = handle
        .control()
        .get_watch(&cli_watch_id)
        .unwrap()
        .expect("cli watch exists");
    assert_eq!(after_cancel.state, WatchState::Cancelled);

    // Confirm zero undelivered watches remain for `parent_tid` and no spurious wakes occurred!
    let remaining = handle
        .control()
        .list_watches(WatchListFilter {
            target_thread_id: None,
            notify_thread_id: Some(parent_tid.clone()),
            delegation_request_id: None,
            state: None,
            include_terminal: false,
            limit: Some(50),
        })
        .unwrap();
    assert!(
        remaining.is_empty(),
        "expected zero undelivered watches after cancel/timeout, got {remaining:?}"
    );
    assert_eq!(
        wake_messages.lock().unwrap().len(),
        1,
        "cancelled/timed-out watches must never trigger spurious parent wakes"
    );

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo_021_watch_delivery_failure_backoff_circuit_breaker_and_no_transcript_spam_e2e() {
    use workbench_core::harness::HarnessError;
    use workbench_core::watch::{MAX_WATCH_DELIVERY_FAILURES, get_watch_delivery_retry_state};

    let dir = temp_test_dir("wo-021-watch-circuit-breaker");
    let db_path = dir.join("workbench.sqlite");
    let now = unix_epoch_ms();

    let (parent_tid, watch_id) = {
        let mut db = WorkbenchDb::open(&db_path).expect("open db");
        let ws = db
            .open_or_create_project(r"D:\wo-021-watch-breaker", now)
            .expect("create project");
        let parent = db
            .create_thread(
                &ws.id,
                "agy 父会话",
                HarnessKind::Agy,
                Some("gemini-4-neon"),
                None,
                None,
                now,
            )
            .expect("create parent");
        let child = db
            .create_thread(&ws.id, "已完成子会话", HarnessKind::Agy, None, None, None, now)
            .expect("create child");
        let watch = register_watch(
            &mut db,
            &RegisterWatchRequest {
                delegation_request_id: None,
                target_thread_id: child.id,
                target_host_id: None,
                notify_thread_id: parent.id.clone(),
                timeout_ms: Some(60_000),
            },
            Some(&InitialTerminalSnapshot {
                outcome: WatchTerminalOutcome::Succeeded,
                result_cursor_seq: Some(1),
                failure_reason: None,
            }),
            now,
        )
        .expect("register pending watch")
        .record()
        .clone();
        (parent.id, watch.id)
    };

    let attempt_times: Arc<Mutex<Vec<Instant>>> = Arc::new(Mutex::new(Vec::new()));
    let make_failing_agy_factory = |log: Arc<Mutex<Vec<Instant>>>| -> AgyClientFactory {
        Arc::new(move |_req: &AgySessionLaunchRequest| {
            log.lock().unwrap().push(Instant::now());
            Err(HarnessError::new(
                "simulated persistent agy pre-dispatch failure",
            ))
        })
    };

    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default().with_control_pipe(false),
        None,
        None,
        Some(make_failing_agy_factory(Arc::clone(&attempt_times))),
    );

    // Backoff schedule: attempt #1 (~0s) -> 2s -> attempt #2 (~2s) -> 8s -> attempt #3 (~10s) -> Undeliverable.
    wait_until(Duration::from_secs(20), || {
        handle
            .control()
            .get_watch(&watch_id)
            .ok()
            .flatten()
            .is_some_and(|w| w.state == WatchState::Undeliverable)
    });

    // Wait several timer ticks after circuit break to prove retries completely stopped.
    thread::sleep(Duration::from_millis(800));

    let times = attempt_times.lock().unwrap().clone();
    assert_eq!(
        times.len(),
        MAX_WATCH_DELIVERY_FAILURES as usize,
        "watch delivery must trip circuit breaker after exactly {MAX_WATCH_DELIVERY_FAILURES} consecutive failures, got {} attempts",
        times.len()
    );
    assert!(
        times[1].duration_since(times[0]) >= Duration::from_millis(1_800),
        "first retry must respect ~2s backoff, got {:?}",
        times[1].duration_since(times[0])
    );
    assert!(
        times[2].duration_since(times[1]) >= Duration::from_millis(7_500),
        "second retry must respect ~8s backoff, got {:?}",
        times[2].duration_since(times[1])
    );

    let tripped = handle
        .control()
        .get_watch(&watch_id)
        .unwrap()
        .expect("watch row exists");
    assert_eq!(tripped.state, WatchState::Undeliverable);
    assert!(
        tripped.failure_reason.as_deref().is_some_and(|s| {
            s.contains("熔断") && s.contains("simulated persistent agy pre-dispatch failure")
        }),
        "unexpected terminal failure_reason: {:?}",
        tripped.failure_reason
    );

    // Inspect SQLite parent transcript: MUST contain at most 1 `[workbench thread watch]` message
    // and 1 clear circuit-breaker failure notice (ZERO per-retry spam).
    {
        let db = WorkbenchDb::open(&db_path).expect("open db for transcript check");
        assert!(
            get_watch_delivery_retry_state(&db, &watch_id)
                .unwrap()
                .is_none(),
            "retry metadata must be cleared after circuit break"
        );
        let tail = db.load_transcript_tail(&parent_tid, 100).unwrap();
        let watch_user_msgs = tail
            .items
            .iter()
            .filter(|it| match &it.item {
                TranscriptItem::UserMessage { content, .. } => {
                    content.contains("[workbench thread watch]")
                }
                _ => false,
            })
            .count();
        let breaker_notices = tail
            .items
            .iter()
            .filter(|it| match &it.item {
                TranscriptItem::SystemNotice { content, .. } => content.contains("已熔断停止重试"),
                _ => false,
            })
            .count();
        let repeated_err_notices = tail
            .items
            .iter()
            .filter(|it| match &it.item {
                TranscriptItem::SystemNotice { content, .. } => {
                    content.contains("agy 启动/派发失败")
                }
                _ => false,
            })
            .count();
        assert_eq!(
            watch_user_msgs, 1,
            "parent transcript must contain exactly 1 [workbench thread watch] message, got {watch_user_msgs}"
        );
        assert_eq!(
            breaker_notices, 1,
            "parent transcript must contain exactly 1 circuit-breaker notice, got {breaker_notices}"
        );
        assert_eq!(
            repeated_err_notices, 0,
            "watch-wake retries must not spam per-attempt dispatch failure notices, got {repeated_err_notices}"
        );
    }

    handle.shutdown();

    // Cold restart on the same DB MUST NOT pick up the terminal circuit-broken watch again!
    let handle2 = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default().with_control_pipe(false),
        None,
        None,
        Some(make_failing_agy_factory(Arc::clone(&attempt_times))),
    );
    thread::sleep(Duration::from_millis(600));
    assert_eq!(
        attempt_times.lock().unwrap().len(),
        MAX_WATCH_DELIVERY_FAILURES as usize,
        "process restart must NEVER re-pick up a circuit-broken watch"
    );
    let after_restart = handle2
        .control()
        .get_watch(&watch_id)
        .unwrap()
        .expect("watch row exists after restart");
    assert_eq!(after_restart.state, WatchState::Undeliverable);

    handle2.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
