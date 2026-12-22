//! End-to-end integration tests for `M4-04` (`sb-cli.exe` + Windows Named Pipe control
//! bridge + Pi/agy credential injection & revocation) and `M4-05` (real-process bidirectional
//! `TerminateProcess` mutual-fate probes with zero surviving PIDs).

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use workbench_core::command::{
    AgyClientFactory, AgySessionLaunchRequest, CoreEvent, CoreRuntime, CoreRuntimeConfig,
    EventSeqGuard, PiClientFactory, PiSessionLaunchRequest, UiCommand,
};
use workbench_core::control::{
    ENV_SB_CLI_PATH, ENV_SB_CONTROL_PIPE, ENV_SB_SESSION_TOKEN, ENV_WORKBENCH_CLI_PATH,
    ENV_WORKBENCH_CONTROL_PIPE, ENV_WORKBENCH_SESSION_TOKEN, PipeControlRequest,
    SessionControlCommand, send_pipe_control_request,
};
use workbench_core::harness::agy::AgyClient;
use workbench_core::harness::pi::PiClient;
use workbench_core::model::{HarnessKind, TranscriptItem};
use workbench_core::process::{
    BidirectionalProcessLink, ENV_SB_PARENT_PID, ENV_WORKBENCH_PARENT_PID, LifecycleMode,
    ManagedProcessTree, ParentWatchTarget, arm_parent_exit_watchdog_from_env, is_process_alive,
    spawn_parent_exit_watchdog, terminate_process_by_pid, wait_pids_exited,
};
use workbench_core::store::WorkbenchDb;

const CLI_BIN: &str = env!("CARGO_BIN_EXE_sb-cli");

fn temp_test_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "gpui-workbench-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

fn run_cli(
    pipe_name: &str,
    token: &str,
    args: &[&str],
) -> (i32, Value, String) {
    let output = Command::new(CLI_BIN)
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

#[cfg(windows)]
#[test]
fn m4_04_workbench_cli_binary_is_lightweight_console_subsystem() {
    let bytes = std::fs::read(CLI_BIN).expect("read compiled sb-cli.exe");
    assert!(bytes.len() >= 0x100 && &bytes[0..2] == b"MZ", "valid PE MZ header");
    let pe_offset = u32::from_le_bytes(bytes[0x3c..0x40].try_into().unwrap()) as usize;
    assert_eq!(&bytes[pe_offset..pe_offset + 4], b"PE\0\0", "valid PE signature");
    let opt_header = pe_offset + 24;
    let magic = u16::from_le_bytes(bytes[opt_header..opt_header + 2].try_into().unwrap());
    assert!(
        magic == 0x20b || magic == 0x10b,
        "valid PE32/PE32+ optional header magic: {magic:#x}"
    );
    // OptionalHeader.Subsystem is at offset 68 for both PE32 and PE32+.
    let subsystem =
        u16::from_le_bytes(bytes[opt_header + 68..opt_header + 70].try_into().unwrap());
    assert_eq!(
        subsystem, 3,
        "sb-cli.exe must be IMAGE_SUBSYSTEM_WINDOWS_CUI (3=console), got {subsystem}"
    );
}

#[cfg(windows)]
#[test]
fn m4_04_real_workbench_cli_named_pipe_end_to_end_and_security_enforcement() {
    let dir = temp_test_dir("m4-04-cli-pipe");
    let db_path = dir.join("workbench.sqlite");

    // Seed workspace + caller thread (Pi) + unrelated thread (agy) + reference thread with transcript.
    let (ws_id, caller_pi_tid, other_agy_tid, ref_tid) = {
        let mut db = WorkbenchDb::open(&db_path).expect("open db");
        let now = 1_700_000_000_000_i64;
        let ws = db
            .open_or_create_project(r"D:\m4-04-cli-workspace", now)
            .expect("create project");
        let user_origin = workbench_core::model::SubmitOrigin::user(None, 0);
        let (pi_thr, _, _) = db
            .submit_prompt(
                &ws.id,
                None,
                "pi caller root",
                HarnessKind::Pi,
                None,
                None,
                &user_origin,
                now + 1,
            )
            .expect("create pi caller thread");
        let (agy_thr, _, _) = db
            .submit_prompt(
                &ws.id,
                None,
                "agy other root",
                HarnessKind::Agy,
                None,
                None,
                &user_origin,
                now + 2,
            )
            .expect("create agy other thread");
        let (ref_thr, _, _) = db
            .submit_prompt(
                &ws.id,
                None,
                "summarize build status",
                HarnessKind::Codex,
                None,
                None,
                &user_origin,
                now + 3,
            )
            .expect("create ref thread");
        db.append_transcript_item(
            &ref_thr.id,
            &TranscriptItem::AssistantMessage {
                id: "ref-final-msg".into(),
                content: "M4-04 集成基线全绿，核心通道无丢帧。".into(),
                timestamp: "10:00".into(),
                is_streaming: false,
                blocks: Vec::new(),
            },
            now + 4,
        )
        .expect("append finalized assistant msg");
        db.append_transcript_item(
            &ref_thr.id,
            &TranscriptItem::AssistantMessage {
                id: "ref-draft-msg".into(),
                content: "streaming draft should be excluded".into(),
                timestamp: "10:01".into(),
                is_streaming: true,
                blocks: Vec::new(),
            },
            now + 5,
        )
        .expect("append streaming draft");
        (ws.id, pi_thr.id, agy_thr.id, ref_thr.id)
    };

    let handle = CoreRuntime::spawn_file(db_path.clone(), CoreRuntimeConfig::default());
    let pipe_name = handle
        .control_pipe_name()
        .expect("CoreRuntime must expose active Named Pipe on Windows")
        .to_string();

    let pi_cred = handle
        .session_credentials()
        .issue(&caller_pi_tid, HarnessKind::Pi, None)
        .expect("issue pi bearer token");
    let agy_cred = handle
        .session_credentials()
        .issue(&other_agy_tid, HarnessKind::Agy, None)
        .expect("issue agy bearer token");
    assert_eq!(pi_cred.token.len(), 64);

    // 1. `delegate start` via real `workbench-cli.exe` succeeds and binds to verified caller token.
    let (code, start_json, _) = run_cli(
        &pipe_name,
        &pi_cred.token,
        &[
            "--format",
            "compact",
            "delegate",
            "start",
            "--request-id",
            "cli-del-req-1",
            "--prompt",
            "verify M4-04 named pipe",
            "--harness",
            "agy",
            "--workspace-id",
            &ws_id,
        ],
    );
    assert_eq!(code, 0, "delegate start must succeed: {start_json}");
    assert_eq!(start_json["ok"], json!(true));
    assert_eq!(start_json["caller_thread_id"], json!(caller_pi_tid));
    assert_eq!(
        start_json["caller_principal"],
        json!(format!("pi:{caller_pi_tid}"))
    );
    let del_id = start_json["delegation"]["id"]
        .as_str()
        .expect("delegation id present")
        .to_string();
    assert_eq!(start_json["delegation"]["phase"], json!("registered"));

    // 2. `thread status` (by delegation_id and by own thread_id) succeeds.
    let (code, status_json, _) = run_cli(
        &pipe_name,
        &pi_cred.token,
        &["thread", "status", "--delegation-id", &del_id],
    );
    assert_eq!(code, 0, "thread status by delegation_id: {status_json}");
    assert_eq!(status_json["delegation"]["id"], json!(del_id));

    let (code, self_status, _) = run_cli(
        &pipe_name,
        &pi_cred.token,
        &["thread", "status", "--thread-id", &caller_pi_tid],
    );
    assert_eq!(code, 0, "thread status by own thread_id: {self_status}");
    assert_eq!(self_status["thread"]["id"], json!(caller_pi_tid));

    // 3. `thread read` (both `result` and `messages` views) returns finalized transcript data.
    let (code, read_res, _) = run_cli(
        &pipe_name,
        &pi_cred.token,
        &["thread", "read", "--thread-id", &ref_tid, "--view", "result"],
    );
    assert_eq!(code, 0, "thread read result: {read_res}");
    assert_eq!(
        read_res["result"]["content"],
        json!("M4-04 集成基线全绿，核心通道无丢帧。")
    );

    let (code, read_msgs, _) = run_cli(
        &pipe_name,
        &pi_cred.token,
        &[
            "thread",
            "read",
            "--thread-id",
            &ref_tid,
            "--view",
            "messages",
            "--limit",
            "10",
        ],
    );
    assert_eq!(code, 0, "thread read messages: {read_msgs}");
    assert_eq!(read_msgs["messages"].as_array().map(Vec::len), Some(2));

    // 4. `thread send` on authorized thread persists new user turn.
    let (code, send_json, _) = run_cli(
        &pipe_name,
        &pi_cred.token,
        &[
            "thread",
            "send",
            "--thread-id",
            &caller_pi_tid,
            "--message",
            "follow-up via workbench-cli",
        ],
    );
    assert_eq!(code, 0, "thread send: {send_json}");
    assert_eq!(send_json["thread_id"], json!(caller_pi_tid));

    // 5. Anti-spoofing: smuggled `caller_thread_id` / `caller_principal` / `parent_thread_id`
    //    inside raw Named Pipe JSON request args MUST be ignored in favor of token identity.
    let spoof_reply = send_pipe_control_request(
        &pipe_name,
        &PipeControlRequest {
            token: pi_cred.token.clone(),
            command: SessionControlCommand::DelegateStart,
            request_id: Some("spoof-attempt-1".into()),
            args: json!({
                "caller_thread_id": other_agy_tid,
                "caller_principal": format!("agy:{other_agy_tid}"),
                "parent_thread_id": other_agy_tid,
                "prompt": "attempt caller spoof",
            }),
        },
        Duration::from_secs(3),
    )
    .expect("raw pipe roundtrip");
    assert!(spoof_reply.ok);
    let spoof_data = spoof_reply.data.expect("spoof reply data");
    assert_eq!(spoof_data["caller_thread_id"], json!(caller_pi_tid));
    assert_eq!(
        spoof_data["delegation"]["parent_thread_id"],
        json!(caller_pi_tid)
    );
    assert_eq!(
        spoof_data["delegation"]["caller_principal"],
        json!(format!("pi:{caller_pi_tid}"))
    );

    // 6. Security: forged token -> 401 Unauthorized (exit code 3).
    let (code, forged_json, _) = run_cli(
        &pipe_name,
        &"ab".repeat(32),
        &["thread", "status", "--delegation-id", &del_id],
    );
    assert_eq!(code, 3);
    assert_eq!(forged_json["status_code"], json!(401));
    assert_eq!(forged_json["error"], json!("invalid_token"));

    // 7. Security: cross-session unauthorized query / send / cancel -> 403 Forbidden (exit code 3).
    let (code, x_del_status, _) = run_cli(
        &pipe_name,
        &agy_cred.token,
        &["thread", "status", "--delegation-id", &del_id],
    );
    assert_eq!(code, 3);
    assert_eq!(x_del_status["status_code"], json!(403));

    let (code, x_thr_status, _) = run_cli(
        &pipe_name,
        &agy_cred.token,
        &["thread", "status", "--thread-id", &caller_pi_tid],
    );
    assert_eq!(code, 3);
    assert_eq!(x_thr_status["status_code"], json!(403));

    let (code, x_send, _) = run_cli(
        &pipe_name,
        &agy_cred.token,
        &[
            "thread",
            "send",
            "--thread-id",
            &caller_pi_tid,
            "--message",
            "unauthorized hijack",
        ],
    );
    assert_eq!(code, 3);
    assert_eq!(x_send["status_code"], json!(403));

    let (code, x_cancel, _) = run_cli(
        &pipe_name,
        &agy_cred.token,
        &["thread", "cancel", "--delegation-id", &del_id],
    );
    assert_eq!(code, 3);
    assert_eq!(x_cancel["status_code"], json!(403));

    // 8. Authorized `thread cancel` succeeds and transitions delegation to `cancelled`.
    let (code, cancel_json, _) = run_cli(
        &pipe_name,
        &pi_cred.token,
        &[
            "thread",
            "cancel",
            "--delegation-id",
            &del_id,
            "--reason",
            "cancelled via workbench-cli",
        ],
    );
    assert_eq!(code, 0, "authorized cancel must succeed: {cancel_json}");
    assert_eq!(cancel_json["delegation"]["phase"], json!("cancelled"));

    // 9. Security: revoked token -> 401 Unauthorized (`revoked_token`).
    assert!(handle.session_credentials().revoke_token(&pi_cred.token));
    let (code, revoked_json, _) = run_cli(
        &pipe_name,
        &pi_cred.token,
        &["thread", "status", "--delegation-id", &del_id],
    );
    assert_eq!(code, 3);
    assert_eq!(revoked_json["status_code"], json!(401));
    assert_eq!(revoked_json["error"], json!("revoked_token"));

    // 10. Security: expired token -> 401 Unauthorized (`expired_token`).
    let exp_cred = handle
        .session_credentials()
        .issue(&caller_pi_tid, HarnessKind::Pi, Some(Duration::from_millis(1)))
        .expect("issue short-lived token");
    thread::sleep(Duration::from_millis(25));
    let (code, expired_json, _) = run_cli(
        &pipe_name,
        &exp_cred.token,
        &["thread", "status", "--delegation-id", &del_id],
    );
    assert_eq!(code, 3);
    assert_eq!(expired_json["status_code"], json!(401));
    assert_eq!(expired_json["error"], json!("expired_token"));

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(windows)]
#[test]
fn m4_04_pi_and_agy_launch_injects_session_env_and_revokes_on_reclaim_or_exit() {
    let dir = temp_test_dir("m4-04-env-inject");
    let db_path = dir.join("workbench.sqlite");
    let pi_session_file = dir.join("pi-sess-m404.jsonl");
    let pi_header = json!({
        "type": "session",
        "version": 3,
        "id": "pi-sess-m404",
        "cwd": dir.to_string_lossy(),
    });
    std::fs::write(&pi_session_file, format!("{pi_header}\n")).expect("write pi session file");

    let pi_captured_env: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let agy_captured_env: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));

    let pi_env_sink = Arc::clone(&pi_captured_env);
    let pi_sf_str = pi_session_file.to_string_lossy().into_owned();
    let pi_factory: PiClientFactory = Arc::new(move |req: &PiSessionLaunchRequest| {
        *pi_env_sink.lock().unwrap() = req.env.clone();
        let sf_clone = pi_sf_str.clone();
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let req_val: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                let id = req_val.get("id").cloned().unwrap_or(json!("1"));
                let cmd = req_val.get("type").and_then(Value::as_str).unwrap_or("");
                match cmd {
                    "get_state" => {
                        let resp = json!({
                            "type": "response",
                            "id": id,
                            "command": "get_state",
                            "success": true,
                            "data": {
                                "sessionId": "pi-sess-m404",
                                "sessionFile": sf_clone,
                                "isStreaming": false,
                                "isCompacting": false,
                                "thinkingLevel": "medium",
                                "model": { "id": "pi-default", "provider": "anthropic", "name": "Pi Default" }
                            }
                        });
                        let _ = writeln!(w, "{resp}");
                        let _ = w.flush();
                    }
                    "get_available_models" => {
                        let resp = json!({
                            "type": "response",
                            "id": id,
                            "command": "get_available_models",
                            "success": true,
                            "data": { "models": [] }
                        });
                        let _ = writeln!(w, "{resp}");
                        let _ = w.flush();
                    }
                    "prompt" => {
                        let resp = json!({
                            "type": "response",
                            "id": id,
                            "command": "prompt",
                            "success": true,
                            "data": {}
                        });
                        let _ = writeln!(w, "{resp}");
                        let _ = writeln!(w, "{}", json!({ "type": "agent_start" }));
                        let _ = writeln!(w, "{}", json!({ "type": "agent_end", "messages": [] }));
                        let _ = w.flush();
                    }
                    other => {
                        let resp = json!({
                            "type": "response",
                            "id": id,
                            "command": other,
                            "success": true,
                            "data": { "levels": ["medium"], "entries": [] }
                        });
                        let _ = writeln!(w, "{resp}");
                        let _ = w.flush();
                    }
                }
                line.clear();
            }
        });
        Ok(PiClient::from_io(s2c_read, c2s_write))
    });

    let agy_env_sink = Arc::clone(&agy_captured_env);
    let (agy_close_tx, agy_close_rx) = std::sync::mpsc::channel::<()>();
    let agy_close_rx = Arc::new(Mutex::new(agy_close_rx));
    let agy_factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        *agy_env_sink.lock().unwrap() = req.env.clone();
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let close_rx = Arc::clone(&agy_close_rx);
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let req_val: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                let id = req_val.get("id").cloned().unwrap_or(json!(1));
                let method = req_val.get("method").and_then(Value::as_str).unwrap_or("");
                match method {
                    "initialize" => {
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": 1,
                                "agentCapabilities": { "loadSession": true }
                            }
                        });
                        let _ = writeln!(w, "{resp}");
                        let _ = w.flush();
                    }
                    "session/new" => {
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "sessionId": "agy-sess-m404",
                                "configOptions": [],
                                "availableModels": []
                            }
                        });
                        let _ = writeln!(w, "{resp}");
                        let _ = w.flush();
                    }
                    "session/prompt" => {
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "stopReason": "end_turn" }
                        });
                        let _ = writeln!(w, "{resp}");
                        let _ = w.flush();
                        // Block until the test signals agy process exit, then drop stdout so disconnect fires.
                        let _ = close_rx.lock().unwrap().recv_timeout(Duration::from_secs(10));
                        break;
                    }
                    _ => {}
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io(s2c_read, c2s_write))
    });

    let ws_id = {
        let mut db = WorkbenchDb::open(&db_path).expect("open db");
        let ws = db
            .open_or_create_project(&dir.to_string_lossy(), 1_700_000_000_000)
            .expect("seed project");
        ws.id
    };

    let cfg = CoreRuntimeConfig::default()
        .with_pi_idle_reclaim_timeout(None)
        .with_agy_idle_reclaim_timeout(None);
    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        cfg,
        None,
        Some(pi_factory),
        Some(agy_factory),
    );
    let expected_pipe = handle
        .control_pipe_name()
        .expect("pipe server active")
        .to_string();

    let mut guard = EventSeqGuard::new();
    handle
        .try_send(UiCommand::LoadInitialState {
            thread_page_size: 20,
        })
        .expect("load initial state");
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(ev) = handle.recv_event_timeout(Duration::from_millis(100)) {
            assert!(guard.accept_seq(ev.seq));
            if matches!(ev.event, CoreEvent::InitialStateLoaded(_)) {
                break;
            }
        }
    }
    assert!(!ws_id.is_empty());

    // Submit Pi prompt -> triggers Pi spawn with injected control env.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "hello pi".into(),
            harness: HarnessKind::Pi,
            model_id: None,
            thinking_level: None,
            origin: workbench_core::model::SubmitOrigin::user(None, 0),
            references: Vec::new(),
        })
        .expect("submit pi prompt");
    let mut pi_tid = String::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(ev) = handle.recv_event_timeout(Duration::from_millis(100)) {
            assert!(guard.accept_seq(ev.seq));
            match ev.event {
                CoreEvent::PromptSubmitted { thread, .. } if thread.harness == HarnessKind::Pi => {
                    pi_tid = thread.id;
                }
                CoreEvent::ThreadStateUpdated { thread_id, state, .. }
                    if thread_id == pi_tid
                        && matches!(state, workbench_core::model::ThreadRunState::Idle) =>
                {
                    break;
                }
                _ => {}
            }
        }
    }
    assert!(!pi_tid.is_empty());

    // Submit agy prompt -> triggers agy spawn with injected control env.
    handle
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "hello agy".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: workbench_core::model::SubmitOrigin::user(None, 0),
            references: Vec::new(),
        })
        .expect("submit agy prompt");
    let mut agy_tid = String::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(ev) = handle.recv_event_timeout(Duration::from_millis(100)) {
            assert!(guard.accept_seq(ev.seq));
            match ev.event {
                CoreEvent::PromptSubmitted { thread, .. } if thread.harness == HarnessKind::Agy => {
                    agy_tid = thread.id;
                }
                CoreEvent::ThreadStateUpdated { thread_id, state, .. }
                    if thread_id == agy_tid
                        && matches!(state, workbench_core::model::ThreadRunState::Idle) =>
                {
                    break;
                }
                _ => {}
            }
        }
    }
    assert!(!agy_tid.is_empty());

    let find_env = |vars: &[(String, String)], key: &str| -> Option<String> {
        vars.iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    };

    let pi_env = pi_captured_env.lock().unwrap().clone();
    let agy_env = agy_captured_env.lock().unwrap().clone();

    let self_pid_str = std::process::id().to_string();
    assert_eq!(
        find_env(&pi_env, ENV_SB_CONTROL_PIPE).as_deref(),
        Some(expected_pipe.as_str())
    );
    assert_eq!(
        find_env(&agy_env, ENV_SB_CONTROL_PIPE).as_deref(),
        Some(expected_pipe.as_str())
    );
    assert_eq!(
        find_env(&pi_env, ENV_SB_PARENT_PID).as_deref(),
        Some(self_pid_str.as_str())
    );
    assert_eq!(
        find_env(&agy_env, ENV_SB_PARENT_PID).as_deref(),
        Some(self_pid_str.as_str())
    );
    assert!(
        find_env(&pi_env, ENV_SB_CLI_PATH).is_some(),
        "SB_CLI_PATH should resolve sb-cli.exe"
    );

    // Backwards-compatible legacy WORKBENCH_* vars are also dual-written with matching values.
    assert_eq!(
        find_env(&pi_env, ENV_WORKBENCH_CONTROL_PIPE).as_deref(),
        Some(expected_pipe.as_str())
    );
    assert_eq!(
        find_env(&agy_env, ENV_WORKBENCH_CONTROL_PIPE).as_deref(),
        Some(expected_pipe.as_str())
    );
    assert_eq!(
        find_env(&pi_env, ENV_WORKBENCH_PARENT_PID).as_deref(),
        Some(self_pid_str.as_str())
    );
    assert_eq!(
        find_env(&agy_env, ENV_WORKBENCH_PARENT_PID).as_deref(),
        Some(self_pid_str.as_str())
    );
    assert_eq!(
        find_env(&pi_env, ENV_WORKBENCH_CLI_PATH),
        find_env(&pi_env, ENV_SB_CLI_PATH)
    );

    let pi_token = find_env(&pi_env, ENV_SB_SESSION_TOKEN).expect("pi SB token injected");
    let agy_token = find_env(&agy_env, ENV_SB_SESSION_TOKEN).expect("agy SB token injected");
    assert_eq!(
        find_env(&pi_env, ENV_WORKBENCH_SESSION_TOKEN).as_deref(),
        Some(pi_token.as_str())
    );
    assert_eq!(
        find_env(&agy_env, ENV_WORKBENCH_SESSION_TOKEN).as_deref(),
        Some(agy_token.as_str())
    );
    assert_eq!(pi_token.len(), 64);
    assert_eq!(agy_token.len(), 64);
    assert_ne!(pi_token, agy_token);

    // Both injected tokens work through the real `sb-cli.exe` via SB_* env vars.
    let (code, pi_del, _) = run_cli(
        &expected_pipe,
        &pi_token,
        &[
            "delegate",
            "start",
            "--request-id",
            "from-pi-env",
            "--prompt",
            "pi delegated task",
        ],
    );
    assert_eq!(code, 0, "pi injected token works: {pi_del}");
    assert_eq!(pi_del["caller_principal"], json!(format!("pi:{pi_tid}")));

    // Legacy WORKBENCH_* fallback also works when SB_* env vars are absent.
    let legacy_out = Command::new(CLI_BIN)
        .args(["thread", "status", "--limit", "5"])
        .env_remove(ENV_SB_CONTROL_PIPE)
        .env_remove(ENV_SB_SESSION_TOKEN)
        .env_remove(ENV_SB_PARENT_PID)
        .env(ENV_WORKBENCH_CONTROL_PIPE, &expected_pipe)
        .env(ENV_WORKBENCH_SESSION_TOKEN, &pi_token)
        .env_remove(ENV_WORKBENCH_PARENT_PID)
        .output()
        .expect("spawn sb-cli with legacy WORKBENCH_* fallback");
    assert!(
        legacy_out.status.success(),
        "sb-cli legacy WORKBENCH_* fallback must succeed: {}",
        String::from_utf8_lossy(&legacy_out.stderr)
    );

    // Primary SB_* takes precedence over stale/invalid legacy WORKBENCH_* values.
    let precedence_out = Command::new(CLI_BIN)
        .args(["thread", "status", "--limit", "5"])
        .env(ENV_SB_CONTROL_PIPE, &expected_pipe)
        .env(ENV_SB_SESSION_TOKEN, &pi_token)
        .env_remove(ENV_SB_PARENT_PID)
        .env(ENV_WORKBENCH_CONTROL_PIPE, r"\\.\pipe\invalid-legacy-pipe")
        .env(ENV_WORKBENCH_SESSION_TOKEN, "0000")
        .env_remove(ENV_WORKBENCH_PARENT_PID)
        .output()
        .expect("spawn sb-cli with SB_* precedence");
    assert!(
        precedence_out.status.success(),
        "sb-cli SB_* must override legacy WORKBENCH_*: {}",
        String::from_utf8_lossy(&precedence_out.stderr)
    );

    let (code, agy_del, _) = run_cli(
        &expected_pipe,
        &agy_token,
        &[
            "delegate",
            "start",
            "--request-id",
            "from-agy-env",
            "--prompt",
            "agy delegated task",
        ],
    );
    assert_eq!(code, 0, "agy injected token works: {agy_del}");
    assert_eq!(agy_del["caller_principal"], json!(format!("agy:{agy_tid}")));

    // Reclaiming Pi immediately revokes Pi's token while agy's token remains active.
    handle
        .try_send(UiCommand::ReclaimIdleProcess {
            harness: HarnessKind::Pi,
        })
        .expect("reclaim pi");
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if handle
            .session_credentials()
            .active_token_for(&pi_tid, HarnessKind::Pi)
            .is_none()
        {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let (code, revoked_pi, _) = run_cli(&expected_pipe, &pi_token, &["thread", "status"]);
    assert_eq!(code, 3);
    assert_eq!(revoked_pi["status_code"], json!(401));
    assert_eq!(revoked_pi["error"], json!("revoked_token"));

    // agy token is still valid until agy exits; once agy disconnects, its token is revoked immediately.
    let (code, agy_still_ok, _) = run_cli(&expected_pipe, &agy_token, &["thread", "status"]);
    assert_eq!(code, 0, "agy token still valid: {agy_still_ok}");

    let _ = agy_close_tx.send(());
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if handle
            .session_credentials()
            .active_token_for(&agy_tid, HarnessKind::Agy)
            .is_none()
        {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let (code, revoked_agy, _) = run_cli(&expected_pipe, &agy_token, &["thread", "status"]);
    assert_eq!(code, 3);
    assert_eq!(revoked_agy["status_code"], json!(401));
    assert_eq!(revoked_agy["error"], json!("revoked_token"));

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Self-re-exec helper entry point for `M4-05` real-process bidirectional `TerminateProcess` tests.
/// No-op during normal `cargo test` unless `WORKBENCH_M405_HELPER_ROLE` is explicitly set.
#[test]
fn m4_05_real_process_helper_entry() {
    let Ok(role) = std::env::var("WORKBENCH_M405_HELPER_ROLE") else {
        return;
    };

    match role.as_str() {
        "companion_watch_parent" => {
            // Child side: block on parent kernel handle via WaitForSingleObject(INFINITE).
            if arm_parent_exit_watchdog_from_env(42)
                .expect("arm parent watchdog from env")
                .is_none()
            {
                let ppid: u32 = std::env::var("WORKBENCH_M405_EXPLICIT_PPID")
                    .expect("explicit ppid")
                    .parse()
                    .expect("parse ppid");
                spawn_parent_exit_watchdog(ParentWatchTarget::Pid(ppid), 42)
                    .expect("spawn parent exit watchdog");
            }
            println!(
                "{}",
                json!({ "ready": true, "companion_pid": std::process::id() })
            );
            let _ = std::io::stdout().flush();
            loop {
                thread::sleep(Duration::from_secs(60));
            }
        }
        "parent_dir_a" => {
            // Direction A parent: hosts a Job Object process tree (`cmd.exe` + `PING.EXE`),
            // a standalone companion watching parent handle via WaitForSingleObject, AND a real
            // `workbench-cli.exe --watch-parent-pid <self_pid>` blocked on a holding Named Pipe.
            let mut job_cmd = Command::new("cmd.exe");
            job_cmd
                .args(["/C", "ping -n 60 127.0.0.1 >nul"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let tree = ManagedProcessTree::spawn(&mut job_cmd).expect("spawn Job tree");

            let deadline = Instant::now() + Duration::from_secs(4);
            let mut job_pids = Vec::new();
            while Instant::now() < deadline {
                job_pids = tree.alive_pids().expect("query job pids");
                if job_pids.len() >= 2 {
                    break;
                }
                thread::sleep(Duration::from_millis(30));
            }
            assert!(
                job_pids.len() >= 2,
                "expected cmd.exe + ping.exe inside Job Object, got {job_pids:?}"
            );

            // Spawn standalone companion outside Job Object to prove WaitForSingleObject alone works.
            let current_exe = std::env::current_exe().expect("current_exe");
            let mut comp_cmd = Command::new(&current_exe);
            comp_cmd
                .args(["--exact", "m4_05_real_process_helper_entry", "--nocapture"])
                .env("WORKBENCH_M405_HELPER_ROLE", "companion_watch_parent")
                .env(ENV_SB_PARENT_PID, std::process::id().to_string())
                .env_remove(ENV_WORKBENCH_PARENT_PID)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let mut comp_child = comp_cmd.spawn().expect("spawn standalone companion");
            let comp_pid = comp_child.id();
            let comp_stdout = comp_child.stdout.take().expect("companion stdout");
            let mut comp_reader = BufReader::new(comp_stdout);
            let mut line = String::new();
            loop {
                line.clear();
                let n = comp_reader.read_line(&mut line).expect("read companion line");
                assert!(n > 0, "companion exited prematurely");
                if line.contains("\"ready\":true") {
                    break;
                }
            }

            // Spawn real `workbench-cli.exe` blocked on a slow/unresponsive pipe while watching parent PID.
            let holding_pipe = format!(
                r"\\.\pipe\gpui-workbench-m405-hold-{}",
                std::process::id()
            );
            #[cfg(windows)]
            let _hold_server = spawn_holding_named_pipe(&holding_pipe);

            let mut cli_cmd = Command::new(CLI_BIN);
            cli_cmd
                .args([
                    "--pipe",
                    &holding_pipe,
                    "--token",
                    "0000",
                    "--watch-parent-pid",
                    &std::process::id().to_string(),
                    "--timeout-ms",
                    "30000",
                    "thread",
                    "status",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let cli_child = cli_cmd.spawn().expect("spawn workbench-cli watcher");
            let cli_pid = cli_child.id();

            // Give workbench-cli.exe a brief moment to arm its parent-exit watchdog and connect.
            thread::sleep(Duration::from_millis(120));

            println!(
                "{}",
                json!({
                    "ready": true,
                    "parent_pid": std::process::id(),
                    "job_pids": job_pids,
                    "companion_pid": comp_pid,
                    "cli_pid": cli_pid,
                })
            );
            let _ = std::io::stdout().flush();

            // Keep alive until killed by TerminateProcess from the test driver.
            let _keep_tree = tree;
            let _keep_comp = comp_child;
            let _keep_cli = cli_child;
            loop {
                thread::sleep(Duration::from_secs(60));
            }
        }
        "parent_dir_b" => {
            // Direction B parent: hosts a Job Object child tree AND a Bidirectionally Coupled
            // companion (`LifecycleMode::DesktopCoupled`). When the companion is hard-killed by
            // `TerminateProcess`, the parent watchdog must exit the parent and kill the Job tree!
            let mut job_cmd = Command::new("cmd.exe");
            job_cmd
                .args(["/C", "ping -n 60 127.0.0.1 >nul"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let tree = ManagedProcessTree::spawn(&mut job_cmd).expect("spawn Job tree");

            let deadline = Instant::now() + Duration::from_secs(4);
            let mut job_pids = Vec::new();
            while Instant::now() < deadline {
                job_pids = tree.alive_pids().expect("query job pids");
                if job_pids.len() >= 2 {
                    break;
                }
                thread::sleep(Duration::from_millis(30));
            }
            assert!(
                job_pids.len() >= 2,
                "expected cmd.exe + ping.exe inside Job Object, got {job_pids:?}"
            );

            let current_exe = std::env::current_exe().expect("current_exe");
            let mut comp_cmd = Command::new(&current_exe);
            comp_cmd
                .args(["--exact", "m4_05_real_process_helper_entry", "--nocapture"])
                .env("WORKBENCH_M405_HELPER_ROLE", "companion_watch_parent")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());

            let mut link = BidirectionalProcessLink::spawn(
                &mut comp_cmd,
                LifecycleMode::DesktopCoupled,
                vec![tree.job()],
                99,
            )
            .expect("spawn DesktopCoupled companion link");
            let comp_pid = link.companion_pid();
            let (_, comp_stdout, _) = link.take_stdio();
            let mut comp_reader = BufReader::new(comp_stdout.expect("companion stdout"));
            let mut line = String::new();
            loop {
                line.clear();
                let n = comp_reader.read_line(&mut line).expect("read companion line");
                assert!(n > 0, "companion exited prematurely");
                if line.contains("\"ready\":true") {
                    break;
                }
            }

            println!(
                "{}",
                json!({
                    "ready": true,
                    "parent_pid": std::process::id(),
                    "companion_pid": comp_pid,
                    "job_pids": job_pids,
                })
            );
            let _ = std::io::stdout().flush();

            let _keep_tree = tree;
            let _keep_link = link;
            loop {
                thread::sleep(Duration::from_secs(60));
            }
        }
        other => panic!("unknown WORKBENCH_M405_HELPER_ROLE: {other}"),
    }
}

#[cfg(windows)]
fn spawn_holding_named_pipe(pipe_name: &str) -> thread::JoinHandle<()> {
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};

    const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
    const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
    const PIPE_WAIT: u32 = 0x0000_0000;
    const INVALID_HANDLE_VALUE: *mut c_void = (-1isize) as *mut c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateNamedPipeW(
            lp_name: *const u16,
            dw_open_mode: u32,
            dw_pipe_mode: u32,
            n_max_instances: u32,
            n_out_buffer_size: u32,
            n_in_buffer_size: u32,
            n_default_time_out: u32,
            lp_security_attributes: *const c_void,
        ) -> *mut c_void;
        fn ConnectNamedPipe(h_named_pipe: *mut c_void, lp_overlapped: *mut c_void) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    let wide: Vec<u16> = pipe_name.encode_utf16().chain(std::iter::once(0)).collect();
    let raw = unsafe {
        CreateNamedPipeW(
            wide.as_ptr(),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_WAIT,
            4,
            4096,
            4096,
            0,
            null(),
        )
    };
    assert!(!raw.is_null() && raw != INVALID_HANDLE_VALUE);
    let raw_usize = raw as usize;
    thread::spawn(move || {
        let h = raw_usize as *mut c_void;
        unsafe {
            let _ = ConnectNamedPipe(h, null_mut());
        }
        // Deliberately hold the connected pipe open without replying so `workbench-cli.exe` stays blocked.
        thread::sleep(Duration::from_secs(60));
        unsafe {
            let _ = CloseHandle(h);
        }
    })
}

fn read_ready_json_line(stdout: std::process::ChildStdout) -> Value {
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).expect("read helper stdout");
        assert!(n > 0, "helper process exited before emitting ready JSON");
        let trimmed = line.trim();
        if trimmed.starts_with('{')
            && let Ok(val) = serde_json::from_str::<Value>(trimmed)
            && val.get("ready") == Some(&json!(true))
        {
            return val;
        }
    }
}

#[cfg(windows)]
#[test]
fn m4_05_real_process_kill_parent_terminates_job_tree_companion_and_cli_zero_survivors() {
    let current_exe = std::env::current_exe().expect("current_exe");
    let mut cmd = Command::new(&current_exe);
    cmd.args(["--exact", "m4_05_real_process_helper_entry", "--nocapture"])
        .env("WORKBENCH_M405_HELPER_ROLE", "parent_dir_a")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut parent = cmd.spawn().expect("spawn Direction-A real parent");
    let info = read_ready_json_line(parent.stdout.take().expect("parent stdout"));

    let parent_pid = info["parent_pid"].as_u64().unwrap() as u32;
    let companion_pid = info["companion_pid"].as_u64().unwrap() as u32;
    let cli_pid = info["cli_pid"].as_u64().unwrap() as u32;
    let job_pids: Vec<u32> = info["job_pids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_u64().unwrap() as u32)
        .collect();

    let mut all_pids = vec![parent_pid, companion_pid, cli_pid];
    all_pids.extend_from_slice(&job_pids);

    for &pid in &all_pids {
        assert!(
            is_process_alive(pid),
            "PID {pid} must be alive prior to TerminateProcess (all={all_pids:?})"
        );
    }

    // Hard-kill the parent via Win32 `TerminateProcess` (simulates Task Manager End Task).
    terminate_process_by_pid(parent_pid, 137).expect("TerminateProcess parent");
    let _ = parent.wait();

    // Every single PID (parent + Job cmd.exe + Job ping.exe + WaitForSingleObject companion +
    // blocked workbench-cli.exe) MUST exit promptly with ZERO surviving processes.
    wait_pids_exited(&all_pids, Duration::from_secs(4)).unwrap_or_else(|survivors| {
        for &pid in &survivors {
            let _ = terminate_process_by_pid(pid, 1);
        }
        panic!(
            "Direction A (kill parent) left surviving orphan PIDs: {survivors:?} (tracked={all_pids:?})"
        );
    });
}

#[cfg(windows)]
#[test]
fn m4_05_real_process_kill_companion_terminates_parent_and_job_tree_zero_survivors() {
    let current_exe = std::env::current_exe().expect("current_exe");
    let mut cmd = Command::new(&current_exe);
    cmd.args(["--exact", "m4_05_real_process_helper_entry", "--nocapture"])
        .env("WORKBENCH_M405_HELPER_ROLE", "parent_dir_b")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut parent = cmd.spawn().expect("spawn Direction-B real parent");
    let info = read_ready_json_line(parent.stdout.take().expect("parent stdout"));

    let parent_pid = info["parent_pid"].as_u64().unwrap() as u32;
    let companion_pid = info["companion_pid"].as_u64().unwrap() as u32;
    let job_pids: Vec<u32> = info["job_pids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_u64().unwrap() as u32)
        .collect();

    let mut all_pids = vec![parent_pid, companion_pid];
    all_pids.extend_from_slice(&job_pids);

    for &pid in &all_pids {
        assert!(
            is_process_alive(pid),
            "PID {pid} must be alive prior to TerminateProcess (all={all_pids:?})"
        );
    }

    // Hard-kill the COMPANION child via Win32 `TerminateProcess`.
    terminate_process_by_pid(companion_pid, 137).expect("TerminateProcess companion");

    // Parent's reverse watchdog MUST terminate the Job Object tree and exit the parent immediately,
    // leaving ZERO surviving PIDs across the entire coupled pair + Job tree.
    wait_pids_exited(&all_pids, Duration::from_secs(4)).unwrap_or_else(|survivors| {
        for &pid in &survivors {
            let _ = terminate_process_by_pid(pid, 1);
        }
        panic!(
            "Direction B (kill companion) left surviving orphan PIDs: {survivors:?} (tracked={all_pids:?})"
        );
    });
    let _ = parent.wait();
}
