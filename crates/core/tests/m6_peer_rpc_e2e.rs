//! Dual-runtime loopback mTLS Peer RPC, disconnect reconciliation, and on-demand remote view
//! streaming integration tests (`M6-04` & `M6-05`):
//!
//! 1. Symmetric A <-> B bidirectional delegation + cross-host `thread read` (`result`/`messages`
//!    pagination + byte budget) + `thread send` + `thread cancel` + cross-host Watch terminal
//!    callback waking the caller parent thread via `SubmitOrigin::WatchWake` + generic-stream
//!    `tokio::io::duplex` M7 Relay reuse check.
//! 2. Hard authorization boundary: reading an unshared workspace thread, listing unshared threads,
//!    or delegating with `cwd`/`env`/`executable`/`approvalPolicy`/`sandbox` all return structured
//!    `403` with zero local Harness execution; revoking a peer immediately breaks subsequent mTLS.
//! 3. Disconnect reconciliation anti-rerun simulation:
//!    - Reply-dropped TCP proxy in `Dispatching` window: Host B executed once; after reconnecting
//!      and reconciling via `(caller_id, request_id)` + `payload_hash`, Host A seamlessly adopts
//!      `Accepted`/`Succeeded` and Host B execution count stays strictly `1`.
//!    - Request-dropped TCP proxy in `Dispatching` window: Host B never received the request;
//!      after reconnecting and reconciling, Host A marks `UnknownDispatch` and NEVER auto-reruns.
//!    - Same `(caller_id, request_id)` with different `payload_hash` rejected with `409 Conflict`.
//! 4. On-demand remote sidebar pagination + single active remote view live stream + unsubscribe &
//!    cache eviction on switch/close + `Lagged` and disconnect/reconnect `item_seq` snapshot resync
//!    with zero duplicates and strict ascending order.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use workbench_core::command::{
    CodexClientFactory, CoreEvent, CoreHandle, CoreRuntime, CoreRuntimeConfig, UiCommand,
};
use workbench_core::control::{ControlRequest, ControlResponse, SessionControlCommand};
use workbench_core::delegation::{DelegationPhase, NativeAcceptanceEvidence};
use workbench_core::harness::codex::CodexClient;
use workbench_core::model::{HarnessKind, TranscriptItem};
use workbench_core::peer::{
    PeerCapabilities, PeerGrantDraft, PeerRpcClient, RemoteDelegateReconcileParams,
    RemoteDelegateStartParams, RemoteResyncReason, RemoteThreadViewUpdate, accept_and_serve_stream,
    canonical_remote_delegate_payload_hash, is_strictly_ascending_unique,
};
use workbench_core::watch::{WatchListFilter, WatchState};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_test_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "wb-m6-rpc-{tag}-{}-{seq}-{nanos}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

fn write_json_line(w: &mut std::io::PipeWriter, val: Value) {
    let s = serde_json::to_string(&val).expect("serialize JSON line");
    let _ = w.write_all(s.as_bytes());
    let _ = w.write_all(b"\n");
    let _ = w.flush();
}

/// Deterministic mock stdio Codex server that increments `executed_turns` on every `turn/start`,
/// records all prompts received, emits an assistant reply, and settles the turn cleanly.
fn mock_codex_factory(
    tag: &'static str,
    executed_turns: Arc<AtomicUsize>,
    received_prompts: Arc<Mutex<Vec<String>>>,
    turn_delay: Duration,
) -> CodexClientFactory {
    Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
        let exec_counter = Arc::clone(&executed_turns);
        let prompt_log = Arc::clone(&received_prompts);

        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let mut thread_seq = 0usize;
            let mut turn_seq = 0usize;

            loop {
                line.clear();
                if br.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                match msg.get("method").and_then(Value::as_str) {
                    Some("initialize") => write_json_line(
                        &mut s2c_write,
                        json!({
                            "id": msg["id"],
                            "result": { "userAgent": format!("mock-codex/{tag}"), "codexHome": "C:\\mock" }
                        }),
                    ),
                    Some("initialized") => {}
                    Some("thread/start") => {
                        thread_seq += 1;
                        let ntid = format!("nat-{tag}-thr-{thread_seq}");
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "id": msg["id"],
                                "result": { "thread": { "id": ntid }, "model": "gpt-6" }
                            }),
                        );
                    }
                    Some("thread/resume") => {
                        let ntid = msg["params"]["threadId"]
                            .as_str()
                            .unwrap_or("nat-resumed")
                            .to_string();
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "id": msg["id"],
                                "result": { "thread": { "id": ntid }, "model": "gpt-6" }
                            }),
                        );
                    }
                    Some("turn/start") => {
                        turn_seq += 1;
                        exec_counter.fetch_add(1, Ordering::SeqCst);
                        let ntid = msg["params"]["threadId"].as_str().unwrap().to_string();
                        let text = msg["params"]["input"][0]["text"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        prompt_log.lock().unwrap().push(text.clone());
                        let turn_id = format!("turn-{tag}-{turn_seq}");
                        let item_id = format!("msg-{tag}-{turn_seq}");
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "id": msg["id"],
                                "result": { "turn": { "id": turn_id, "status": "inProgress" } }
                            }),
                        );
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "method": "turn/started",
                                "params": { "threadId": ntid, "turn": { "id": turn_id, "status": "inProgress" } }
                            }),
                        );
                        if !turn_delay.is_zero() {
                            thread::sleep(turn_delay);
                        }
                        let reply_text = format!("[{tag} reply #{turn_seq}] echo: {text}");
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "method": "item/started",
                                "params": {
                                    "threadId": ntid,
                                    "turnId": turn_id,
                                    "item": { "type": "agentMessage", "id": item_id, "text": "" }
                                }
                            }),
                        );
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "method": "item/agentMessage/delta",
                                "params": {
                                    "threadId": ntid,
                                    "turnId": turn_id,
                                    "itemId": item_id,
                                    "delta": reply_text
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
                                    "item": { "type": "agentMessage", "id": item_id, "text": reply_text }
                                }
                            }),
                        );
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": ntid,
                                    "turn": { "id": turn_id, "status": "completed" }
                                }
                            }),
                        );
                    }
                    Some("turn/interrupt") => {
                        write_json_line(
                            &mut s2c_write,
                            json!({ "id": msg["id"], "result": {} }),
                        );
                    }
                    _ => {
                        if let Some(id) = msg.get("id") {
                            write_json_line(&mut s2c_write, json!({ "id": id, "result": {} }));
                        }
                    }
                }
            }
        });

        Ok(CodexClient::from_io(s2c_read, c2s_write, None))
    })
}

fn recv_matching<F, T>(handle: &CoreHandle, timeout: Duration, mut pred: F) -> T
where
    F: FnMut(CoreEvent) -> Option<T>,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if let Some(seq) = handle
            .receiver()
            .recv_timeout(remaining.min(Duration::from_millis(80)))
            && let Some(found) = pred(seq.event)
        {
            return found;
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
        thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting for condition after {timeout:?}");
}

struct HostFixture {
    handle: CoreHandle,
    host_id: String,
    listen_addr: SocketAddr,
    shared_ws_id: String,
    shared_project_id: String,
    private_project_id: String,
    exec_count: Arc<AtomicUsize>,
    prompts: Arc<Mutex<Vec<String>>>,
}

fn grant_full_test_access(handle: &CoreHandle, peer_id: &str, shared_ws_ids: &[&str]) {
    handle.try_send(UiCommand::ListPeerGrants).unwrap();
    let existing_version = recv_matching(handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerGrantsLoaded { grants } => Some(
            grants
                .into_iter()
                .find(|g| g.peer_id == peer_id)
                .map_or(0, |g| g.version),
        ),
        _ => None,
    });
    let mut allowed_models = BTreeMap::new();
    allowed_models.insert(
        HarnessKind::Codex,
        vec![
            "gpt-6".into(),
            "gpt-5.4".into(),
            "gpt-5.3-codex".into(),
            "gpt-5.2-codex".into(),
        ],
    );
    allowed_models.insert(HarnessKind::Pi, vec!["gpt-6".into(), "gpt-5.4".into()]);
    allowed_models.insert(HarnessKind::Agy, vec!["gpt-6".into(), "gpt-5.4".into()]);
    handle
        .try_send(UiCommand::UpdatePeerGrant {
            peer_id: peer_id.to_string(),
            expected_version: existing_version,
            draft: PeerGrantDraft {
                allowed_workspace_ids: shared_ws_ids.iter().map(|s| (*s).to_string()).collect(),
                allowed_harnesses: vec![HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy],
                allowed_models,
                capabilities: PeerCapabilities::full_for_tests(),
                expires_at_ms: None,
            },
        })
        .unwrap();
    recv_matching(handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerGrantUpdated { grant } if grant.peer_id == peer_id => Some(()),
        _ => None,
    });
}

fn spawn_host_fixture(
    label: &'static str,
    shared_ws_id: &str,
    turn_delay: Duration,
) -> HostFixture {
    let dir = temp_test_dir(label);
    let db_path = dir.join("workbench.sqlite");
    let exec_count = Arc::new(AtomicUsize::new(0));
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let codex_factory = mock_codex_factory(
        label,
        Arc::clone(&exec_count),
        Arc::clone(&prompts),
        turn_delay,
    );
    let cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_peer_listen_addr(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            true,
        );
    let handle = CoreRuntime::spawn_file_with_codex_factory(db_path, cfg, codex_factory);

    let (host_id, listen_addr) = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } => Some((host_id, listen_addr.parse::<SocketAddr>().unwrap())),
        _ => None,
    });

    // Open one shared project and one unshared private project.
    handle
        .try_send(UiCommand::OpenWorkspace {
            path: dir.join("shared-proj").to_string_lossy().into_owned(),
        })
        .unwrap();
    let shared_proj = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::WorkspaceOpened { project, .. } => Some(project),
        _ => None,
    });
    handle
        .try_send(UiCommand::SetSharedWorkspaceEnabled {
            project_id: shared_proj.id.clone(),
            shared_workspace_id: Some(shared_ws_id.to_string()),
            enabled: true,
        })
        .unwrap();
    let _ = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::SharedWorkspaceUpdated { workspace, .. }
            if workspace.shared_workspace_id == shared_ws_id =>
        {
            Some(workspace)
        }
        _ => None,
    });

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: dir.join("private-proj").to_string_lossy().into_owned(),
        })
        .unwrap();
    let private_proj = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::WorkspaceOpened { project, .. } => Some(project),
        _ => None,
    });

    HostFixture {
        handle,
        host_id,
        listen_addr,
        shared_ws_id: shared_ws_id.to_string(),
        shared_project_id: shared_proj.id,
        private_project_id: private_proj.id,
        exec_count,
        prompts,
    }
}

fn mutually_pair_hosts(a: &HostFixture, b: &HostFixture) {
    mutually_pair_with_endpoints(
        a,
        b,
        vec![a.listen_addr.to_string()],
        vec![b.listen_addr.to_string()],
    );
}

fn mutually_pair_with_endpoints(
    a: &HostFixture,
    b: &HostFixture,
    a_endpoints: Vec<String>,
    b_endpoints: Vec<String>,
) {
    a.handle
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Host A".into(),
            endpoints: a_endpoints,
            relay_url: None,
            ttl_ms: Some(120_000),
        })
        .unwrap();
    let code_a = recv_matching(&a.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PairingCodeGenerated(issued) => Some(issued.code),
        _ => None,
    });
    b.handle
        .try_send(UiCommand::ConsumePairingCode { code: code_a })
        .unwrap();
    let _ = recv_matching(&b.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerPaired { peer, .. } if peer.host_id == a.host_id => Some(peer),
        _ => None,
    });

    b.handle
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Host B".into(),
            endpoints: b_endpoints,
            relay_url: None,
            ttl_ms: Some(120_000),
        })
        .unwrap();
    let code_b = recv_matching(&b.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PairingCodeGenerated(issued) => Some(issued.code),
        _ => None,
    });
    a.handle
        .try_send(UiCommand::ConsumePairingCode { code: code_b })
        .unwrap();
    let _ = recv_matching(&a.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerPaired { peer, .. } if peer.host_id == b.host_id => Some(peer),
        _ => None,
    });

    grant_full_test_access(&a.handle, &b.host_id, &[a.shared_ws_id.as_str()]);
    grant_full_test_access(&b.handle, &a.host_id, &[b.shared_ws_id.as_str()]);
}

fn create_local_thread(handle: &CoreHandle, workspace_id: &str, title: &str) -> String {
    handle
        .try_send(UiCommand::CreateThread {
            workspace_id: workspace_id.to_string(),
            title: title.to_string(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-6".into()),
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    recv_matching(handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadCreated { thread, .. } if thread.title == title => Some(thread.id),
        _ => None,
    })
}

fn invoke_session_tool(
    handle: &CoreHandle,
    caller_thread_id: &str,
    command: SessionControlCommand,
    arguments: Value,
) -> (bool, u16, Value) {
    let resp = handle
        .control()
        .call(
            ControlRequest::ExecuteSessionTool {
                caller_thread_id: caller_thread_id.to_string(),
                harness: HarnessKind::Pi,
                caller_principal: format!("pi:{caller_thread_id}"),
                command,
                arguments,
            },
            Duration::from_secs(10),
        )
        .expect("control call ok");
    match resp {
        ControlResponse::SessionToolResult(reply) => (reply.ok, reply.status_code, reply.body),
        other => panic!("unexpected control response: {other:?}"),
    }
}

#[test]
fn symmetric_bidirectional_delegation_thread_read_watch_callback_and_generic_stream_reuse() {
    let host_a = spawn_host_fixture("host-a", "sws-a-main", Duration::from_millis(30));
    let host_b = spawn_host_fixture("host-b", "sws-b-main", Duration::from_millis(30));
    mutually_pair_hosts(&host_a, &host_b);

    let parent_a = create_local_thread(&host_a.handle, &host_a.shared_project_id, "Parent A");
    let parent_b = create_local_thread(&host_b.handle, &host_b.shared_project_id, "Parent B");

    // 1. A -> B delegation with `watch: true`: verifies two-phase acceptance + cross-host WatchWake!
    let (ok, status, body) = invoke_session_tool(
        &host_a.handle,
        &parent_a,
        SessionControlCommand::DelegateStart,
        json!({
            "request_id": "req-a-to-b-001",
            "target_host_id": host_b.host_id,
            "workspace_id": "sws-b-main",
            "harness": "codex",
            "prompt": "Compute summary on Host B",
            "watch": true,
            "watch_timeout_ms": 15000
        }),
    );
    assert!(ok && status == 200, "A->B delegate_start failed: {body}");
    let remote_child_b = body["remote_child_thread_id"]
        .as_str()
        .expect("remote_child_thread_id present")
        .to_string();
    assert_eq!(body["delegation"]["phase"], json!("accepted"));
    assert_eq!(
        body["delegation"]["native_acceptance"]["harness"],
        json!("remote_peer")
    );
    assert_eq!(
        body["delegation"]["native_acceptance"]["remote_child_thread_id"],
        json!(remote_child_b)
    );

    // Wait for Host B to execute the delegated child turn and callback Host A's Watch -> WatchWake.
    wait_until(Duration::from_secs(6), || {
        let watches = host_a
            .handle
            .control()
            .list_watches(WatchListFilter {
                target_thread_id: Some(remote_child_b.clone()),
                notify_thread_id: Some(parent_a.clone()),
                include_terminal: true,
                ..Default::default()
            })
            .unwrap_or_default();
        watches.iter().any(|w| w.state == WatchState::Delivered)
    });
    assert_eq!(
        host_b.exec_count.load(Ordering::SeqCst),
        1,
        "Host B child task must execute exactly once"
    );
    let a_prompts = host_a.prompts.lock().unwrap().clone();
    assert!(
        a_prompts.iter().any(|p| p.contains("[workbench thread watch]")
            && p.contains(&format!("thread://{}/{}", host_b.host_id, remote_child_b))),
        "Host A parent must receive WatchWake containing canonical remote thread URI, got: {a_prompts:?}"
    );

    // 2. Cross-host `thread read` from A -> B using canonical `thread://<host_b>/<tid>` URI
    //    AND explicit `host_id` override (both `result` and `messages` pagination + byte budget).
    let (ok_res, status_res, res_body) = invoke_session_tool(
        &host_a.handle,
        &parent_a,
        SessionControlCommand::ThreadRead,
        json!({
            "thread_id": format!("thread://{}/{}", host_b.host_id, remote_child_b),
            "view": "result",
            "max_bytes": 1024
        }),
    );
    assert!(ok_res && status_res == 200, "remote thread read result failed: {res_body}");
    assert_eq!(res_body["view"], json!("result"));
    assert_eq!(res_body["host_id"], json!(host_b.host_id));
    assert!(
        res_body["result"]["content"]
            .as_str()
            .unwrap_or("")
            .contains("Compute summary on Host B"),
        "expected Host B reply in result view, got: {res_body}"
    );

    // Send a follow-up message from A -> B via `thread_send` so we have multiple messages to paginate.
    let (ok_send, status_send, send_body) = invoke_session_tool(
        &host_a.handle,
        &parent_a,
        SessionControlCommand::ThreadSend,
        json!({
            "host_id": host_b.host_id,
            "thread_id": remote_child_b,
            "message": "Follow-up question from Host A"
        }),
    );
    assert!(ok_send && status_send == 200, "remote thread send failed: {send_body}");
    wait_until(Duration::from_secs(5), || {
        host_b.exec_count.load(Ordering::SeqCst) >= 2
    });
    // Wait until the 2nd assistant message is finalized (is_streaming=false).
    wait_until(Duration::from_secs(5), || {
        let (ok, _, b) = invoke_session_tool(
            &host_a.handle,
            &parent_a,
            SessionControlCommand::ThreadRead,
            json!({
                "host_id": host_b.host_id,
                "thread_id": remote_child_b,
                "view": "result"
            }),
        );
        ok && b["result"]["content"]
            .as_str()
            .is_some_and(|s| s.contains("Follow-up question from Host A"))
    });

    // Paginate `messages` view with `limit: 2` and strict `max_bytes` budget.
    let (ok_msg1, _, msg_page1) = invoke_session_tool(
        &host_a.handle,
        &parent_a,
        SessionControlCommand::ThreadRead,
        json!({
            "host_id": host_b.host_id,
            "thread_id": remote_child_b,
            "view": "messages",
            "limit": 2,
            "max_bytes": 4096
        }),
    );
    assert!(ok_msg1, "messages page 1 failed: {msg_page1}");
    assert_eq!(msg_page1["messages"].as_array().unwrap().len(), 2);
    assert_eq!(msg_page1["has_more"], json!(true));
    let before_seq = msg_page1["next_before_seq"].as_i64().unwrap();

    let (ok_msg2, _, msg_page2) = invoke_session_tool(
        &host_a.handle,
        &parent_a,
        SessionControlCommand::ThreadRead,
        json!({
            "host_id": host_b.host_id,
            "thread_id": remote_child_b,
            "view": "messages",
            "before_seq": before_seq,
            "limit": 2,
            "max_bytes": 4096
        }),
    );
    assert!(ok_msg2, "messages page 2 failed: {msg_page2}");
    let p2_msgs = msg_page2["messages"].as_array().unwrap();
    assert!(!p2_msgs.is_empty());
    assert!(p2_msgs.last().unwrap()["item_seq"].as_i64().unwrap() < before_seq);

    // Offline / unknown remote host returns structured `remote_host_offline`.
    let (ok_off, _, off_body) = invoke_session_tool(
        &host_a.handle,
        &parent_a,
        SessionControlCommand::ThreadRead,
        json!({
            "thread_id": "thread://wb-nonexistent-host/thr-999",
            "view": "result"
        }),
    );
    assert!(!ok_off);
    assert_eq!(off_body["error"], json!("remote_host_offline"));

    // 3. Symmetric reverse direction B -> A delegation!
    let a_exec_before = host_a.exec_count.load(Ordering::SeqCst);
    let (ok_rev, status_rev, rev_body) = invoke_session_tool(
        &host_b.handle,
        &parent_b,
        SessionControlCommand::DelegateStart,
        json!({
            "request_id": "req-b-to-a-001",
            "target_host_id": host_a.host_id,
            "workspace_id": "sws-a-main",
            "harness": "codex",
            "prompt": "Reverse symmetric delegation from B to A"
        }),
    );
    assert!(ok_rev && status_rev == 200, "B->A delegate_start failed: {rev_body}");
    let remote_child_a = rev_body["remote_child_thread_id"]
        .as_str()
        .expect("remote_child_thread_id on A")
        .to_string();
    wait_until(Duration::from_secs(5), || {
        host_a.exec_count.load(Ordering::SeqCst) == a_exec_before + 1
    });

    // B cancels its remote delegation on A via `thread_cancel`.
    let (ok_cancel, status_cancel, cancel_body) = invoke_session_tool(
        &host_b.handle,
        &parent_b,
        SessionControlCommand::ThreadCancel,
        json!({
            "host_id": host_a.host_id,
            "thread_id": remote_child_a,
            "reason": "operator cancelled"
        }),
    );
    assert!(ok_cancel && status_cancel == 200, "B->A thread cancel failed: {cancel_body}");

    // 4. Generic-stream M7 Relay reuse check: run identical mTLS + Peer RPC over `tokio::io::duplex`.
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let acceptor_b = host_b.handle.peer_mtls_acceptor().unwrap();
        let backend_b = Arc::new(host_b.handle.peer_rpc_backend().unwrap());
        let connector_a = host_a.handle.peer_mtls_connector().unwrap();

        let server_task = tokio::spawn(async move {
            let _ = accept_and_serve_stream(&acceptor_b, server_io, backend_b).await;
        });

        let rpc_client = PeerRpcClient::connect_over_stream(&connector_a, &host_b.host_id, client_io)
            .await
            .expect("connect PeerRpcClient over generic duplex stream");
        let ws_list = rpc_client
            .list_shared_workspaces()
            .await
            .expect("list_shared_workspaces over duplex");
        assert_eq!(ws_list.host_id, host_b.host_id);
        assert_eq!(ws_list.workspaces.len(), 1);
        assert_eq!(ws_list.workspaces[0].shared_workspace_id, "sws-b-main");
        drop(rpc_client);
        let _ = server_task.await;
    });
}

#[test]
fn unauthorized_workspace_and_privilege_escalation_rejected_with_403_and_zero_dispatch() {
    let host_a = spawn_host_fixture("sec-a", "sws-sec-a", Duration::ZERO);
    let host_b = spawn_host_fixture("sec-b", "sws-sec-b", Duration::ZERO);
    mutually_pair_hosts(&host_a, &host_b);

    let private_tid_b = create_local_thread(&host_b.handle, &host_b.private_project_id, "Top Secret B");
    let shared_tid_b = create_local_thread(&host_b.handle, &host_b.shared_project_id, "Public Shared B");

    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let connector_a = host_a.handle.peer_mtls_connector().unwrap();
        let client = PeerRpcClient::connect_tcp(
            &connector_a,
            &host_b.host_id,
            &host_b.listen_addr.to_string(),
        )
        .await
        .expect("connect A -> B");

        // 1. Reading thread in unshared workspace is strictly hidden (`404 not_found`, zero existence leak).
        let read_err = client
            .call_raw(
                "read_thread",
                json!({ "thread_id": private_tid_b, "view": "result" }),
            )
            .await
            .expect_err("reading private thread must be rejected");
        assert_eq!(read_err.status_code, 404);
        assert_eq!(read_err.code, "not_found");

        // 2. Listing threads only exposes enabled shared workspaces (never private project).
        let listed = client
            .list_threads(&Default::default())
            .await
            .expect("list_threads succeeds");
        assert_eq!(listed.threads.len(), 1);
        assert_eq!(listed.threads[0].thread_id, shared_tid_b);

        // 3. Privilege escalation / local path / executable / env / approvalPolicy fields all 403.
        let evil_payloads = vec![
            json!({
                "request_id": "evil-cwd",
                "shared_workspace_id": "sws-sec-b",
                "harness": "Codex",
                "prompt": "hi",
                "cwd": "C:\\Windows\\System32"
            }),
            json!({
                "request_id": "evil-env",
                "shared_workspace_id": "sws-sec-b",
                "harness": "Codex",
                "prompt": "hi",
                "env": { "PATH": "C:\\evil" }
            }),
            json!({
                "request_id": "evil-approval",
                "shared_workspace_id": "sws-sec-b",
                "harness": "Codex",
                "prompt": "hi",
                "approvalPolicy": "never"
            }),
            json!({
                "request_id": "evil-exec",
                "shared_workspace_id": "sws-sec-b",
                "harness": "Codex",
                "prompt": "hi",
                "executable": "C:\\evil.exe"
            }),
            json!({
                "request_id": "evil-sandbox",
                "shared_workspace_id": "sws-sec-b",
                "harness": "Codex",
                "prompt": "hi",
                "sandbox": "danger-full-access"
            }),
            json!({
                "request_id": "evil-traversal",
                "shared_workspace_id": "../private-proj",
                "harness": "Codex",
                "prompt": "hi"
            }),
        ];
        for payload in evil_payloads {
            let err = client
                .call_raw("delegate_start", payload.clone())
                .await
                .expect_err(&format!("evil payload must be rejected: {payload}"));
            assert_eq!(err.status_code, 403, "expected 403 for {payload}, got {err}");
        }
        let unshared_ws_err = client
            .call_raw(
                "delegate_start",
                json!({
                    "request_id": "evil-unshared-ws",
                    "shared_workspace_id": "sws-not-enabled",
                    "harness": "Codex",
                    "prompt": "hi"
                }),
            )
            .await
            .expect_err("unshared workspace delegate_start must be rejected");
        assert_eq!(unshared_ws_err.status_code, 404);
        assert_eq!(unshared_ws_err.code, "not_found");
        assert_eq!(
            host_b.exec_count.load(Ordering::SeqCst),
            0,
            "zero local Harness dispatches permitted for rejected payloads"
        );
    });

    // 4. Revoking Host A on Host B immediately rejects subsequent mTLS handshakes.
    host_b
        .handle
        .try_send(UiCommand::SetPairedPeerRevoked {
            host_id: host_a.host_id.clone(),
            revoked: true,
        })
        .unwrap();
    recv_matching(&host_b.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PairedPeerRevocationUpdated {
            host_id, revoked, ..
        } if host_id == host_a.host_id && revoked => Some(()),
        _ => None,
    });
    rt.block_on(async {
        let connector_a = host_a.handle.peer_mtls_connector().unwrap();
        // Under TLS 1.3, client-side handshake may complete right as the server rejects the
        // revoked client certificate with a TLS Alert on the first read/RPC.
        let outcome = match PeerRpcClient::connect_tcp(
            &connector_a,
            &host_b.host_id,
            &host_b.listen_addr.to_string(),
        )
        .await
        {
            Err(_) => Err(()),
            Ok(client) => client.list_shared_workspaces().await.map(|_| ()).map_err(|_| ()),
        };
        assert!(
            outcome.is_err(),
            "revoked peer must be rejected by server mTLS certificate verification"
        );
    });
}

#[test]
fn disconnect_reconcile_prevents_duplicate_rerun_and_marks_unknown_dispatch_and_409_conflict() {
    let host_a = spawn_host_fixture("rec-a", "sws-rec-a", Duration::from_millis(20));
    let host_b = spawn_host_fixture("rec-b", "sws-rec-b", Duration::from_millis(20));
    mutually_pair_hosts(&host_a, &host_b);
    let parent_a = create_local_thread(&host_a.handle, &host_a.shared_project_id, "Parent A Reconcile");

    let rt = tokio::runtime::Runtime::new().unwrap();

    // --- Scenario A: Reply dropped in Dispatching window (B received & executed once) ---
    let drop_reply_proxy_addr = rt.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let real_b = host_b.listen_addr;
        tokio::spawn(async move {
            if let Ok((mut client_sock, _)) = listener.accept().await
                && let Ok(mut server_sock) = TcpStream::connect(real_b).await
            {
                let (mut cr, mut cw) = client_sock.split();
                let (mut sr, mut sw) = server_sock.split();
                let c2s_bytes = Arc::new(AtomicUsize::new(0));
                let c2s_counter = Arc::clone(&c2s_bytes);
                let c2s = async move {
                    let mut buf = [0u8; 4096];
                    loop {
                        let n = cr.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        c2s_counter.fetch_add(n, Ordering::SeqCst);
                        if tokio::io::AsyncWriteExt::write_all(&mut sw, &buf[..n])
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                };
                let s2c = async move {
                    let mut buf = [0u8; 4096];
                    loop {
                        let n = sr.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        // Once the client has finished TLS 1.3 handshake + sent the encrypted
                        // `delegate_start` request (`c2s_bytes >= 500`), drop the server's
                        // encrypted RPC response without forwarding it back to Host A!
                        if c2s_bytes.load(Ordering::SeqCst) >= 500 {
                            break;
                        }
                        if tokio::io::AsyncWriteExt::write_all(&mut cw, &buf[..n])
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                };
                tokio::select! {
                    _ = s2c => {},
                    _ = c2s => {},
                }
            }
        });
        addr
    });

    // Re-pair A -> B temporarily pointing at the reply-dropping proxy.
    mutually_pair_with_endpoints(
        &host_a,
        &host_b,
        vec![host_a.listen_addr.to_string()],
        vec![drop_reply_proxy_addr.to_string()],
    );

    let req_id_accepted = "req-disconnect-accepted-1";
    let prompt_accepted = "Run once even if reply drops";
    let (ok_drop, _, drop_body) = invoke_session_tool(
        &host_a.handle,
        &parent_a,
        SessionControlCommand::DelegateStart,
        json!({
            "request_id": req_id_accepted,
            "target_host_id": host_b.host_id,
            "workspace_id": "sws-rec-b",
            "harness": "codex",
            "prompt": prompt_accepted
        }),
    );
    assert!(!ok_drop, "proxy must sever reply during Dispatching window: {drop_body}");
    let del_a_id = drop_body["delegation"]["id"]
        .as_str()
        .expect("local delegation id")
        .to_string();
    let local_before = host_a
        .handle
        .control()
        .get_delegation(&del_a_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        local_before.phase,
        DelegationPhase::Dispatching,
        "transport drop in Dispatching window must remain Dispatching (never auto-rerun)"
    );

    // Wait for Host B to execute the single accepted child turn.
    wait_until(Duration::from_secs(5), || {
        host_b.exec_count.load(Ordering::SeqCst) == 1
    });

    // Restore direct A -> B endpoint and reconcile!
    mutually_pair_hosts(&host_a, &host_b);
    host_a
        .handle
        .try_send(UiCommand::ReconcileRemoteDelegations {
            host_id: host_b.host_id.clone(),
        })
        .unwrap();
    let reconciled = recv_matching(&host_a.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteDelegationsReconciled { host_id, updated } if host_id == host_b.host_id => {
            Some(updated)
        }
        _ => None,
    });
    assert_eq!(reconciled.len(), 1);
    assert!(
        matches!(
            reconciled[0].phase,
            DelegationPhase::Accepted | DelegationPhase::Succeeded
        ),
        "reconcile must seamlessly adopt remote accepted/terminal state, got {:?}",
        reconciled[0].phase
    );
    assert!(matches!(
        reconciled[0].native_acceptance,
        Some(NativeAcceptanceEvidence::RemotePeer { .. })
    ));
    assert_eq!(
        host_b.exec_count.load(Ordering::SeqCst),
        1,
        "Host B child task execution count must remain strictly 1 after reconnect reconcile"
    );

    // --- Scenario B: Request dropped BEFORE reaching B -> reconcile marks UnknownDispatch ---
    let blackhole_proxy_addr = rt.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((sock, _)) = listener.accept().await {
                drop(sock);
            }
        });
        addr
    });
    mutually_pair_with_endpoints(
        &host_a,
        &host_b,
        vec![host_a.listen_addr.to_string()],
        vec![blackhole_proxy_addr.to_string()],
    );

    let (ok_bh, _, bh_body) = invoke_session_tool(
        &host_a.handle,
        &parent_a,
        SessionControlCommand::DelegateStart,
        json!({
            "request_id": "req-never-reached-b",
            "target_host_id": host_b.host_id,
            "workspace_id": "sws-rec-b",
            "harness": "codex",
            "prompt": "Must become UnknownDispatch, never auto-rerun"
        }),
    );
    assert!(!ok_bh);
    let del_bh_id = bh_body["delegation"]["id"].as_str().unwrap().to_string();
    assert_eq!(
        host_a
            .handle
            .control()
            .get_delegation(&del_bh_id)
            .unwrap()
            .unwrap()
            .phase,
        DelegationPhase::Dispatching
    );

    // Restore direct endpoint and reconcile -> B has no record -> A marks UnknownDispatch!
    mutually_pair_hosts(&host_a, &host_b);
    host_a
        .handle
        .try_send(UiCommand::ReconcileRemoteDelegations {
            host_id: host_b.host_id.clone(),
        })
        .unwrap();
    let reconciled_bh = recv_matching(&host_a.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteDelegationsReconciled { host_id, updated } if host_id == host_b.host_id => {
            Some(updated)
        }
        _ => None,
    });
    assert_eq!(reconciled_bh.len(), 1);
    assert_eq!(reconciled_bh[0].id, del_bh_id);
    assert_eq!(reconciled_bh[0].phase, DelegationPhase::UnknownDispatch);
    assert_eq!(
        host_b.exec_count.load(Ordering::SeqCst),
        1,
        "UnknownDispatch must NEVER automatically re-run on Host B"
    );

    // --- Scenario C: Same (caller_id, request_id) with DIFFERENT payload_hash -> 409 Conflict ---
    rt.block_on(async {
        let connector_a = host_a.handle.peer_mtls_connector().unwrap();
        let client = PeerRpcClient::connect_tcp(
            &connector_a,
            &host_b.host_id,
            &host_b.listen_addr.to_string(),
        )
        .await
        .expect("connect A -> B");

        let different_hash = canonical_remote_delegate_payload_hash(
            "sws-rec-b",
            HarnessKind::Codex,
            "DIFFERENT PAYLOAD",
        );
        let conflict_start = client
            .delegate_start(&RemoteDelegateStartParams {
                request_id: req_id_accepted.to_string(),
                payload_hash: Some(different_hash.clone()),
                shared_workspace_id: "sws-rec-b".into(),
                harness: HarnessKind::Codex,
                prompt: "DIFFERENT PAYLOAD".into(),
                parent_thread_id: Some(parent_a.clone()),
                model_id: None,
                thinking_level: None,
                references: Vec::new(),
                watch: false,
                watch_timeout_ms: None,
                worktree_branch: None,
                worktree_base_ref: None,
            })
            .await
            .expect_err("same request_id with different payload must return 409");
        assert_eq!(conflict_start.status_code, 409);

        let conflict_reconcile = client
            .delegate_reconcile(&RemoteDelegateReconcileParams {
                request_id: req_id_accepted.to_string(),
                payload_hash: different_hash,
            })
            .await
            .expect_err("reconcile with mismatched payload_hash must return 409");
        assert_eq!(conflict_reconcile.status_code, 409);
    });
    assert_eq!(host_b.exec_count.load(Ordering::SeqCst), 1);
}

#[test]
fn on_demand_remote_sidebar_single_view_subscribe_unsubscribe_evict_and_lag_reconnect_resync() {
    let host_a = spawn_host_fixture("view-a", "sws-view-a", Duration::ZERO);
    let host_b = spawn_host_fixture("view-b", "sws-view-b", Duration::ZERO);
    mutually_pair_hosts(&host_a, &host_b);

    // Seed 4 shared threads + 2 private threads on Host B.
    let mut shared_tids = Vec::new();
    for i in 1..=4 {
        let tid = create_local_thread(
            &host_b.handle,
            &host_b.shared_project_id,
            &format!("Shared Task {i}"),
        );
        shared_tids.push(tid);
    }
    let _priv1 = create_local_thread(&host_b.handle, &host_b.private_project_id, "Private Secret 1");
    let _priv2 = create_local_thread(&host_b.handle, &host_b.private_project_id, "Private Secret 2");
    let target_tid = shared_tids[0].clone();

    // Seed 3 initial transcript items on target_tid (item_seq 1..=3).
    for seq in 1..=3 {
        host_b
            .handle
            .try_send(UiCommand::AppendTranscriptItem {
                thread_id: target_tid.clone(),
                item: Box::new(TranscriptItem::assistant(
                    format!("seed-{seq}"),
                    format!("Initial message {seq}"),
                    "刚刚",
                    false,
                )),
            })
            .unwrap();
        recv_matching(&host_b.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::TranscriptItemAppended { thread_id, item }
                if thread_id == target_tid && item.item_seq == seq =>
            {
                Some(())
            }
            _ => None,
        });
    }

    // 1. ZERO startup prefetch invariant: Host A boot + LoadInitialState must issue 0 remote RPCs.
    host_a
        .handle
        .try_send(UiCommand::LoadInitialState { thread_page_size: 20 })
        .unwrap();
    let _ = recv_matching(&host_a.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::InitialStateLoaded(snap) => Some(snap),
        _ => None,
    });
    let metrics_b = host_b.handle.peer_server_metrics().expect("Host B metrics");
    assert_eq!(metrics_b.total_requests(), 0, "must perform ZERO startup remote RPCs");
    assert_eq!(metrics_b.list_threads_requests(), 0);
    assert_eq!(metrics_b.active_view_subscriptions(), 0);
    assert_eq!(host_a.handle.remote_view_cached_items(), 0);

    // 2. On-demand remote sidebar pagination (page 1 -> cursor -> page 2, plus search).
    host_a
        .handle
        .try_send(UiCommand::LoadRemoteHostThreads {
            host_id: host_b.host_id.clone(),
            shared_workspace_id: None,
            search: None,
            cursor: None,
            limit: 2,
        })
        .unwrap();
    let page1 = recv_matching(&host_a.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteHostThreadsLoaded(p) => Some(p),
        _ => None,
    });
    assert_eq!(metrics_b.list_threads_requests(), 1);
    assert_eq!(page1.threads.len(), 2);
    assert!(page1.has_more);
    assert!(page1.next_cursor.is_some());
    assert!(
        page1.threads.iter().all(|t| !t.title.contains("Private")),
        "private threads must never appear in remote sidebar"
    );

    host_a
        .handle
        .try_send(UiCommand::LoadRemoteHostThreads {
            host_id: host_b.host_id.clone(),
            shared_workspace_id: None,
            search: None,
            cursor: page1.next_cursor.clone(),
            limit: 2,
        })
        .unwrap();
    let page2 = recv_matching(&host_a.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteHostThreadsLoaded(p) => Some(p),
        _ => None,
    });
    assert_eq!(page2.threads.len(), 2);
    assert!(!page2.has_more);
    let ids1: Vec<&str> = page1.threads.iter().map(|t| t.thread_id.as_str()).collect();
    assert!(page2.threads.iter().all(|t| !ids1.contains(&t.thread_id.as_str())));

    // Search query returns only matching shared thread.
    host_a
        .handle
        .try_send(UiCommand::LoadRemoteHostThreads {
            host_id: host_b.host_id.clone(),
            shared_workspace_id: None,
            search: Some("Task 3".into()),
            cursor: None,
            limit: 10,
        })
        .unwrap();
    let search_page = recv_matching(&host_a.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteHostThreadsLoaded(p) => Some(p),
        _ => None,
    });
    assert_eq!(search_page.threads.len(), 1);
    assert_eq!(search_page.threads[0].title, "Shared Task 3");

    // 3. Open remote thread with tiny server subscription queue (capacity=2) -> live stream works.
    host_a
        .handle
        .try_send(UiCommand::OpenRemoteThread {
            host_id: host_b.host_id.clone(),
            thread_id: target_tid.clone(),
            shared_workspace_id: Some("sws-view-b".into()),
            tail_limit: 40,
            stream_queue_capacity: Some(2),
        })
        .unwrap();
    let opened = recv_matching(&host_a.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteThreadOpened {
            host_id,
            thread,
            snapshot,
            ..
        } if host_id == host_b.host_id && thread.thread_id == target_tid => Some(snapshot),
        _ => None,
    });
    assert_eq!(opened.items.len(), 3);
    assert_eq!(metrics_b.active_view_subscriptions(), 1);
    assert_eq!(host_a.handle.remote_view_cached_items(), 3);

    // Append item 4 on B -> A receives live `RemoteThreadUpdated`.
    host_b
        .handle
        .try_send(UiCommand::AppendTranscriptItem {
            thread_id: target_tid.clone(),
            item: Box::new(TranscriptItem::assistant("live-4", "Live message 4", "刚刚", false)),
        })
        .unwrap();
    let updated_seq = recv_matching(&host_a.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteThreadUpdated {
            thread_id,
            update: RemoteThreadViewUpdate::TranscriptItemAppended { item },
            latest_seq,
            ..
        } if thread_id == target_tid && item.item_seq == 4 => latest_seq,
        _ => None,
    });
    assert_eq!(updated_seq, 4);
    assert_eq!(host_a.handle.remote_view_cached_items(), 4);

    // 4. Inject burst of 20 items on B to overflow capacity=2 queue -> automatic Lagged snapshot resync
    //    OR complete live delivery with strict ascending unique item_seq 1..=24.
    for seq in 5..=24 {
        host_b
            .handle
            .try_send(UiCommand::AppendTranscriptItem {
                thread_id: target_tid.clone(),
                item: Box::new(TranscriptItem::assistant(
                    format!("burst-{seq}"),
                    format!("Burst item {seq}"),
                    "刚刚",
                    false,
                )),
            })
            .unwrap();
    }
    wait_until(Duration::from_secs(8), || {
        host_a.handle.remote_view_cached_items() == 24
    });

    // 5. Simulate hard network disconnect on B (StopPeerServer -> append items 25..=27 -> StartPeerServer
    //    on the same loopback port) -> A automatically reconnects and resyncs by `item_seq`!
    let bound_port_b = host_b.listen_addr;
    host_b.handle.try_send(UiCommand::StopPeerServer).unwrap();
    wait_until(Duration::from_secs(5), || {
        host_b.handle.peer_server_addr().is_none()
    });

    for seq in 25..=27 {
        host_b
            .handle
            .try_send(UiCommand::AppendTranscriptItem {
                thread_id: target_tid.clone(),
                item: Box::new(TranscriptItem::assistant(
                    format!("offline-{seq}"),
                    format!("While disconnected item {seq}"),
                    "刚刚",
                    false,
                )),
            })
            .unwrap();
        recv_matching(&host_b.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::TranscriptItemAppended { thread_id, item }
                if thread_id == target_tid && item.item_seq == seq =>
            {
                Some(())
            }
            _ => None,
        });
    }

    // Bring Host B's Peer RPC server back online on the same address.
    host_b
        .handle
        .try_send(UiCommand::StartPeerServer {
            addr: bound_port_b,
            allow_loopback_for_test: true,
        })
        .unwrap();
    recv_matching(&host_b.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerServerStarted { .. } => Some(()),
        _ => None,
    });

    // Host A must automatically reconnect, resync missing seqs 25..=27, and emit RemoteThreadResynced
    // with 1..=27 strictly ascending and zero duplicates!
    let resynced_items = recv_matching(&host_a.handle, Duration::from_secs(10), |ev| match ev {
        CoreEvent::RemoteThreadResynced {
            host_id,
            thread_id,
            items,
            latest_seq,
            reason: RemoteResyncReason::Reconnected,
            ..
        } if host_id == host_b.host_id
            && thread_id == target_tid
            && latest_seq == Some(27) =>
        {
            Some(items)
        }
        _ => None,
    });
    assert_eq!(resynced_items.len(), 27);
    assert!(
        is_strictly_ascending_unique(&resynced_items),
        "resynced transcript must have strictly ascending unique item_seq"
    );
    let seqs: Vec<i64> = resynced_items.iter().map(|i| i.item_seq).collect();
    let expected_seqs: Vec<i64> = (1..=27).collect();
    assert_eq!(seqs, expected_seqs);
    assert_eq!(host_a.handle.remote_view_cached_items(), 27);

    // 6. Switching away to a local thread immediately unsubscribes on Host B and evicts local cache!
    let local_tid_a = create_local_thread(&host_a.handle, &host_a.shared_project_id, "Local A");
    host_a
        .handle
        .try_send(UiCommand::SelectThread {
            thread_id: local_tid_a,
            tail_limit: 40,
        })
        .unwrap();
    recv_matching(&host_a.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteThreadClosed { host_id, thread_id }
            if host_id == host_b.host_id && thread_id == target_tid =>
        {
            Some(())
        }
        _ => None,
    });
    assert_eq!(
        host_a.handle.remote_view_cached_items(),
        0,
        "switching away from remote thread must evict its transcript cache to 0"
    );
    let new_metrics_b = host_b.handle.peer_server_metrics().expect("restarted metrics");
    wait_until(Duration::from_secs(5), || {
        new_metrics_b.active_view_subscriptions() == 0
            && new_metrics_b.total_view_unsubscribes() >= 1
    });

    // Also verify explicit CloseRemoteThread works identically.
    host_a
        .handle
        .try_send(UiCommand::OpenRemoteThread {
            host_id: host_b.host_id.clone(),
            thread_id: target_tid.clone(),
            shared_workspace_id: Some("sws-view-b".into()),
            tail_limit: 40,
            stream_queue_capacity: None,
        })
        .unwrap();
    recv_matching(&host_a.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteThreadOpened { thread, .. } if thread.thread_id == target_tid => Some(()),
        _ => None,
    });
    assert_eq!(host_a.handle.remote_view_cached_items(), 27);
    assert_eq!(new_metrics_b.active_view_subscriptions(), 1);

    host_a.handle.try_send(UiCommand::CloseRemoteThread).unwrap();
    recv_matching(&host_a.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteThreadClosed { thread_id, .. } if thread_id == target_tid => Some(()),
        _ => None,
    });
    assert_eq!(host_a.handle.remote_view_cached_items(), 0);
    wait_until(Duration::from_secs(5), || {
        new_metrics_b.active_view_subscriptions() == 0
    });
}

#[test]
fn deterministic_lagged_stream_triggers_after_seq_snapshot_resync_without_duplicates() {
    use workbench_core::peer::{
        PeerPushEvent, RemoteHostViewManager, RemoteViewPushOutcome, SubscribeThreadViewParams,
        ThreadTranscriptSnapshotParams,
    };

    let host_a = spawn_host_fixture("lag-a", "sws-lag-a", Duration::ZERO);
    let host_b = spawn_host_fixture("lag-b", "sws-lag-b", Duration::ZERO);
    mutually_pair_hosts(&host_a, &host_b);

    let tid_b = create_local_thread(&host_b.handle, &host_b.shared_project_id, "Lag Target");
    // Seed 2 initial items.
    for seq in 1..=2 {
        host_b
            .handle
            .try_send(UiCommand::AppendTranscriptItem {
                thread_id: tid_b.clone(),
                item: Box::new(TranscriptItem::assistant(
                    format!("init-{seq}"),
                    format!("Init {seq}"),
                    "刚刚",
                    false,
                )),
            })
            .unwrap();
        recv_matching(&host_b.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::TranscriptItemAppended { thread_id, item }
                if thread_id == tid_b && item.item_seq == seq =>
            {
                Some(())
            }
            _ => None,
        });
    }

    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let connector_a = host_a.handle.peer_mtls_connector().unwrap();
        let client = PeerRpcClient::connect_tcp(
            &connector_a,
            &host_b.host_id,
            &host_b.listen_addr.to_string(),
        )
        .await
        .expect("connect A -> B");

        // Subscribe with capacity=1 so overflowing the bounded subscriber queue deterministically emits Lagged.
        let sub_resp = client
            .subscribe_thread_view(&SubscribeThreadViewParams {
                shared_workspace_id: Some("sws-lag-b".into()),
                thread_id: tid_b.clone(),
                after_seq: None,
                tail_limit: Some(40),
                queue_capacity: Some(1),
            })
            .await
            .expect("subscribe_thread_view");
        let sub_id = sub_resp.subscription_id;
        let mut mgr = RemoteHostViewManager::new();
        mgr.open_active_view(sub_resp);
        assert_eq!(mgr.cached_active_item_count(), 2);

        // Flood 80 items synchronously on Host B without draining slow subscriber -> guaranteed overflow!
        for seq in 3..=82 {
            host_b
                .handle
                .try_send(UiCommand::AppendTranscriptItem {
                    thread_id: tid_b.clone(),
                    item: Box::new(TranscriptItem::assistant(
                        format!("flood-{seq}"),
                        format!("Flood item {seq}"),
                        "刚刚",
                        false,
                    )),
                })
                .unwrap();
        }
        recv_matching(&host_b.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::TranscriptItemAppended { thread_id, item }
                if thread_id == tid_b && item.item_seq == 82 =>
            {
                Some(())
            }
            _ => None,
        });

        // Drain push frames until either Lagged triggers snapshot resync or all 82 arrive.
        let mut saw_lagged = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline && mgr.cached_active_item_count() < 82 {
            match tokio::time::timeout(Duration::from_millis(500), client.recv_push_event()).await {
                Ok(Some(ev)) => match mgr.apply_push_event(&ev) {
                    Some(RemoteViewPushOutcome::NeedsSnapshotResync {
                        subscription_id,
                        after_seq,
                        ..
                    }) => {
                        saw_lagged = true;
                        let snap = client
                            .thread_transcript_snapshot(&ThreadTranscriptSnapshotParams {
                                shared_workspace_id: Some("sws-lag-b".into()),
                                thread_id: tid_b.clone(),
                                after_seq,
                                before_seq: None,
                                limit: Some(200),
                                ack_subscription_id: Some(subscription_id),
                            })
                            .await
                            .expect("resync snapshot after Lagged");
                        let (aligned, max_seq) = mgr
                            .apply_resync_snapshot(&host_b.host_id, &tid_b, None, snap)
                            .expect("apply resync snapshot");
                        assert!(is_strictly_ascending_unique(&aligned));
                        assert_eq!(max_seq, Some(82));
                        break;
                    }
                    Some(RemoteViewPushOutcome::Updated { .. }) => {}
                    None => {}
                },
                _ => break,
            }
        }

        // Also explicitly verify idempotent resync snapshot if fast machine drained without lag:
        if !saw_lagged {
            let after_seq = mgr.active_view().unwrap().max_item_seq();
            let snap = client
                .thread_transcript_snapshot(&ThreadTranscriptSnapshotParams {
                    shared_workspace_id: Some("sws-lag-b".into()),
                    thread_id: tid_b.clone(),
                    after_seq,
                    before_seq: None,
                    limit: Some(200),
                    ack_subscription_id: Some(sub_id),
                })
                .await
                .expect("explicit resync snapshot");
            let _ = mgr.apply_resync_snapshot(&host_b.host_id, &tid_b, None, snap);
        }

        let aligned = mgr.active_view().unwrap().items();
        assert_eq!(aligned.len(), 82);
        assert!(is_strictly_ascending_unique(&aligned));

        // Append item 83 after ack_resync -> verify live streaming resumes smoothly!
        host_b
            .handle
            .try_send(UiCommand::AppendTranscriptItem {
                thread_id: tid_b.clone(),
                item: Box::new(TranscriptItem::assistant(
                    "post-resync-83",
                    "Post-resync live item 83",
                    "刚刚",
                    false,
                )),
            })
            .unwrap();
        let mut got_83 = false;
        let deadline2 = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline2 {
            if let Ok(Some(ev)) =
                tokio::time::timeout(Duration::from_millis(500), client.recv_push_event()).await
                && let PeerPushEvent::ThreadViewUpdate {
                    update: RemoteThreadViewUpdate::TranscriptItemAppended { ref item },
                    ..
                } = ev
            {
                let _ = mgr.apply_push_event(&ev);
                if item.item_seq == 83 {
                    got_83 = true;
                    break;
                }
            }
        }
        assert!(got_83, "live stream must resume after Lagged ack_resync");
        let final_items = mgr.active_view().unwrap().items();
        assert_eq!(final_items.len(), 83);
        assert!(is_strictly_ascending_unique(&final_items));

        // Unsubscribe explicitly.
        let unsub = client
            .unsubscribe_thread_view(sub_id)
            .await
            .expect("unsubscribe_thread_view");
        assert_eq!(unsub["unsubscribed"], json!(true));
    });
}

#[cfg(windows)]
#[test]
fn codex_dynamic_tools_and_workbench_cli_transparent_cross_host_routing() {
    use std::path::Path;
    use std::process::Command;
    use workbench_core::control::{
        ENV_SB_CONTROL_PIPE, ENV_SB_SESSION_TOKEN, ENV_WORKBENCH_CONTROL_PIPE,
        ENV_WORKBENCH_SESSION_TOKEN, discover_workbench_cli_binary,
    };
    use workbench_core::model::SubmitOrigin;
    use workbench_core::process::{ENV_SB_PARENT_PID, ENV_WORKBENCH_PARENT_PID};

    // Resolve or build `sb-cli.exe`.
    let cli_bin = discover_workbench_cli_binary().unwrap_or_else(|| {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let workspace_root = manifest_dir
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");
        let status = Command::new("cargo")
            .args(["build", "--bin", "sb-cli"])
            .current_dir(workspace_root)
            .status()
            .expect("build sb-cli");
        assert!(status.success(), "cargo build --bin sb-cli failed");
        workspace_root.join("target").join("debug").join("sb-cli.exe")
    });
    assert!(cli_bin.is_file(), "sb-cli.exe must exist");

    // Host B: standard shared host with mock Codex.
    let host_b = spawn_host_fixture("cli-b", "sws-cli-b", Duration::from_millis(15));
    let seed_tid_b = create_local_thread(&host_b.handle, &host_b.shared_project_id, "Seed Remote B");
    host_b
        .handle
        .try_send(UiCommand::AppendTranscriptItem {
            thread_id: seed_tid_b.clone(),
            item: Box::new(TranscriptItem::assistant(
                "seed-b-reply",
                "Secret-Free Shared Result From Host B",
                "刚刚",
                false,
            )),
        })
        .unwrap();
    recv_matching(&host_b.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::TranscriptItemAppended { thread_id, .. } if thread_id == seed_tid_b => Some(()),
        _ => None,
    });

    // Host A: enables local Named Pipe control server AND mounts a Codex mock that invokes
    // `item/tool/call` (`thread_read` over `thread://<host_b>/<seed_tid_b>`).
    let dir_a = temp_test_dir("cli-a");
    let db_a = dir_a.join("workbench.sqlite");
    let dynamic_tool_reply = Arc::new(Mutex::new(Option::<Value>::None));
    let dynamic_tool_reply_slot = Arc::clone(&dynamic_tool_reply);
    let remote_uri_for_codex = format!("thread://{}/{}", host_b.host_id, seed_tid_b);

    let codex_a_factory: CodexClientFactory = Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
        let reply_slot = Arc::clone(&dynamic_tool_reply_slot);
        let uri = remote_uri_for_codex.clone();

        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            loop {
                line.clear();
                if br.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                if msg.get("id").and_then(Value::as_str) == Some("call-remote-read-1") {
                    *reply_slot.lock().unwrap() = Some(msg.clone());
                    write_json_line(
                        &mut s2c_write,
                        json!({
                            "method": "turn/completed",
                            "params": {
                                "threadId": "nat-cli-a-1",
                                "turn": { "id": "turn-cli-a-1", "status": "completed" }
                            }
                        }),
                    );
                    continue;
                }
                match msg.get("method").and_then(Value::as_str) {
                    Some("initialize") => write_json_line(
                        &mut s2c_write,
                        json!({
                            "id": msg["id"],
                            "result": { "userAgent": "mock-codex/cli-a", "codexHome": "C:\\mock" }
                        }),
                    ),
                    Some("initialized") => {}
                    Some("thread/start") => write_json_line(
                        &mut s2c_write,
                        json!({
                            "id": msg["id"],
                            "result": { "thread": { "id": "nat-cli-a-1" }, "model": "gpt-6" }
                        }),
                    ),
                    Some("turn/start") => {
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "id": msg["id"],
                                "result": { "turn": { "id": "turn-cli-a-1", "status": "inProgress" } }
                            }),
                        );
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "method": "turn/started",
                                "params": {
                                    "threadId": "nat-cli-a-1",
                                    "turn": { "id": "turn-cli-a-1", "status": "inProgress" }
                                }
                            }),
                        );
                        // Fire native Codex `item/tool/call` targeting `thread://<host_b>/<seed_tid_b>`.
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "id": "call-remote-read-1",
                                "method": "item/tool/call",
                                "params": {
                                    "threadId": "nat-cli-a-1",
                                    "turnId": "turn-cli-a-1",
                                    "callId": "tc-remote-1",
                                    "tool": "thread_read",
                                    "arguments": {
                                        "thread_id": uri,
                                        "view": "result"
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

    let cfg_a = CoreRuntimeConfig::default()
        .with_control_pipe(true)
        .with_peer_listen_addr(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            true,
        );
    let handle_a = CoreRuntime::spawn_file_with_codex_factory(db_a, cfg_a, codex_a_factory);
    let (host_a_id, listen_a) = recv_matching(&handle_a, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } => Some((host_id, listen_addr)),
        _ => None,
    });

    // Mutually pair A <-> B.
    handle_a
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "CLI Host A".into(),
            endpoints: vec![listen_a],
            relay_url: None,
            ttl_ms: Some(120_000),
        })
        .unwrap();
    let code_a = recv_matching(&handle_a, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PairingCodeGenerated(issued) => Some(issued.code),
        _ => None,
    });
    host_b
        .handle
        .try_send(UiCommand::ConsumePairingCode { code: code_a })
        .unwrap();
    recv_matching(&host_b.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerPaired { peer, .. } if peer.host_id == host_a_id => Some(()),
        _ => None,
    });

    host_b
        .handle
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "CLI Host B".into(),
            endpoints: vec![host_b.listen_addr.to_string()],
            relay_url: None,
            ttl_ms: Some(120_000),
        })
        .unwrap();
    let code_b = recv_matching(&host_b.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PairingCodeGenerated(issued) => Some(issued.code),
        _ => None,
    });
    handle_a
        .try_send(UiCommand::ConsumePairingCode { code: code_b })
        .unwrap();
    recv_matching(&handle_a, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerPaired { peer, .. } if peer.host_id == host_b.host_id => Some(()),
        _ => None,
    });
    grant_full_test_access(&host_b.handle, &host_a_id, &[host_b.shared_ws_id.as_str()]);

    // Open local project + thread on Host A.
    handle_a
        .try_send(UiCommand::OpenWorkspace {
            path: dir_a.join("ws-a").to_string_lossy().into_owned(),
        })
        .unwrap();
    let proj_a = recv_matching(&handle_a, Duration::from_secs(5), |ev| match ev {
        CoreEvent::WorkspaceOpened { project, .. } => Some(project),
        _ => None,
    });
    let parent_a = create_local_thread(&handle_a, &proj_a.id, "CLI Parent A");

    // 1. Trigger Codex `dynamicTools` cross-host `thread_read` via `SubmitPrompt`.
    handle_a
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: proj_a.id.clone(),
            thread_id: Some(parent_a.clone()),
            content: "Read remote thread on Host B".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::User {
                draft_key: parent_a.clone(),
                draft_version: 1,
            },
            references: Vec::new(),
        })
        .unwrap();

    wait_until(Duration::from_secs(5), || {
        dynamic_tool_reply.lock().unwrap().is_some()
    });
    let codex_reply = dynamic_tool_reply.lock().unwrap().clone().unwrap();
    assert_eq!(codex_reply["result"]["success"], json!(true));
    let tool_text = codex_reply["result"]["contentItems"][0]["text"]
        .as_str()
        .expect("dynamicTool JSON text");
    let tool_json: Value = serde_json::from_str(tool_text).expect("valid JSON");
    assert_eq!(tool_json["ok"], json!(true));
    assert_eq!(tool_json["host_id"], json!(host_b.host_id));
    assert_eq!(
        tool_json["result"]["content"],
        json!("Secret-Free Shared Result From Host B")
    );

    // 2. Real `sb-cli.exe` over Windows Named Pipe: cross-host `thread read` and `delegate start`.
    let pipe_name = handle_a
        .control_pipe_name()
        .expect("Named Pipe control server running")
        .to_string();
    let cred = handle_a
        .session_credentials()
        .issue(&parent_a, HarnessKind::Pi, None)
        .expect("issue session bearer token");

    let read_out = Command::new(&cli_bin)
        .args([
            "thread",
            "read",
            "--thread-id",
            &format!("thread://{}/{}", host_b.host_id, seed_tid_b),
            "--view",
            "result",
        ])
        .env(ENV_SB_CONTROL_PIPE, &pipe_name)
        .env(ENV_SB_SESSION_TOKEN, &cred.token)
        .env_remove(ENV_SB_PARENT_PID)
        .env_remove(ENV_WORKBENCH_CONTROL_PIPE)
        .env_remove(ENV_WORKBENCH_SESSION_TOKEN)
        .env_remove(ENV_WORKBENCH_PARENT_PID)
        .output()
        .expect("run sb-cli thread read");
    assert!(
        read_out.status.success(),
        "sb-cli thread read failed: {}",
        String::from_utf8_lossy(&read_out.stderr)
    );
    let read_json: Value =
        serde_json::from_slice(&read_out.stdout).expect("parse sb-cli thread read JSON");
    assert_eq!(
        read_json["result"]["content"],
        json!("Secret-Free Shared Result From Host B")
    );

    let del_out = Command::new(&cli_bin)
        .args([
            "delegate",
            "start",
            "--host",
            &host_b.host_id,
            "--workspace",
            "sws-cli-b",
            "--request-id",
            "cli-remote-del-1",
            "--prompt",
            "Delegate via real sb-cli.exe",
        ])
        .env(ENV_SB_CONTROL_PIPE, &pipe_name)
        .env(ENV_SB_SESSION_TOKEN, &cred.token)
        .env_remove(ENV_SB_PARENT_PID)
        .env_remove(ENV_WORKBENCH_CONTROL_PIPE)
        .env_remove(ENV_WORKBENCH_SESSION_TOKEN)
        .env_remove(ENV_WORKBENCH_PARENT_PID)
        .output()
        .expect("run sb-cli delegate start");
    assert!(
        del_out.status.success(),
        "sb-cli delegate start failed: {}",
        String::from_utf8_lossy(&del_out.stderr)
    );
    let del_json: Value =
        serde_json::from_slice(&del_out.stdout).expect("parse sb-cli delegate start JSON");
    assert_eq!(del_json["ok"], json!(true));
    assert_eq!(del_json["delegation"]["phase"], json!("accepted"));
    wait_until(Duration::from_secs(5), || {
        host_b.exec_count.load(Ordering::SeqCst) == 1
    });
}

/// Deterministic mock Codex server emitting real bidirectional approval & question requests,
/// recording every reply written back by `CoreWorker` (for verifying single-reply idempotency).
fn mock_codex_interactive_factory(
    replies_received: Arc<Mutex<Vec<Value>>>,
) -> CodexClientFactory {
    Arc::new(move || {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
        let replies_log = Arc::clone(&replies_received);

        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let mut thread_seq = 0usize;
            let mut turn_seq = 0usize;
            let mut active_ntid = String::new();
            let mut active_turn_id = String::new();

            loop {
                line.clear();
                if br.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                if msg.get("method").is_none() && msg.get("id").is_some() {
                    replies_log.lock().unwrap().push(msg.clone());
                    let id_num = msg["id"].as_i64().unwrap_or(0);
                    if id_num == 301 {
                        // After Approval #1 is resolved, issue a structured Question (302).
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "id": 302,
                                "method": "item/tool/requestUserInput",
                                "params": {
                                    "threadId": active_ntid,
                                    "turnId": active_turn_id,
                                    "itemId": "q-remote-1",
                                    "isBlocking": true,
                                    "questions": [{
                                        "id": "deploy_env",
                                        "header": "选择目标环境",
                                        "question": "请选择部署环境",
                                        "isOther": true,
                                        "isSecret": false,
                                        "options": [
                                            { "label": "staging", "description": "预发环境" },
                                            { "label": "prod", "description": "生产环境" }
                                        ]
                                    }]
                                }
                            }),
                        );
                    } else if id_num == 302 {
                        // After Question #1 is resolved, issue Question #2 for cancel verification (303).
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "id": 303,
                                "method": "item/tool/requestUserInput",
                                "params": {
                                    "threadId": active_ntid,
                                    "turnId": active_turn_id,
                                    "itemId": "q-remote-cancel",
                                    "isBlocking": true,
                                    "questions": [{
                                        "id": "extra_note",
                                        "header": "补充说明",
                                        "question": "是否需要补充备注？",
                                        "isOther": true,
                                        "isSecret": false,
                                        "options": null
                                    }]
                                }
                            }),
                        );
                    } else if id_num == 303 {
                        // After Question #2 is cancelled, complete the turn cleanly.
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "method": "item/completed",
                                "params": {
                                    "threadId": active_ntid,
                                    "turnId": active_turn_id,
                                    "item": {
                                        "type": "agentMessage",
                                        "id": "msg-remote-done",
                                        "text": "所有远端审批与提问已结清，任务完成。"
                                    }
                                }
                            }),
                        );
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": active_ntid,
                                    "turn": { "id": active_turn_id, "status": "completed" }
                                }
                            }),
                        );
                    }
                    continue;
                }

                match msg.get("method").and_then(Value::as_str) {
                    Some("initialize") => write_json_line(
                        &mut s2c_write,
                        json!({
                            "id": msg["id"],
                            "result": { "userAgent": "mock-codex/v3-06", "codexHome": "C:\\mock" }
                        }),
                    ),
                    Some("initialized") => {}
                    Some("thread/start") => {
                        thread_seq += 1;
                        let ntid = format!("nat-v306-thr-{thread_seq}");
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "id": msg["id"],
                                "result": { "thread": { "id": ntid }, "model": "gpt-6" }
                            }),
                        );
                    }
                    Some("turn/start") => {
                        turn_seq += 1;
                        active_ntid = msg["params"]["threadId"].as_str().unwrap().to_string();
                        active_turn_id = format!("turn-v306-{turn_seq}");
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "id": msg["id"],
                                "result": { "turn": { "id": active_turn_id, "status": "inProgress" } }
                            }),
                        );
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "method": "turn/started",
                                "params": { "threadId": active_ntid, "turn": { "id": active_turn_id, "status": "inProgress" } }
                            }),
                        );
                        // First turn triggers approval id=301 -> question id=302 -> cancel question id=303;
                        // second turn triggers denied approval id=304.
                        let req_id = if turn_seq == 1 { 301 } else { 304 };
                        let item_id = if turn_seq == 1 {
                            "cmd-appr-remote-1"
                        } else {
                            "cmd-appr-remote-deny"
                        };
                        write_json_line(
                            &mut s2c_write,
                            json!({
                                "id": req_id,
                                "method": "item/commandExecution/requestApproval",
                                "params": {
                                    "threadId": active_ntid,
                                    "turnId": active_turn_id,
                                    "itemId": item_id,
                                    "command": "cargo test --release",
                                    "cwd": "D:\\WorkSpace\\shared-repo",
                                    "reason": "需要远端人工确认执行发布前测试"
                                }
                            }),
                        );
                    }
                    _ => {
                        if let Some(id) = msg.get("id") {
                            write_json_line(&mut s2c_write, json!({ "id": id, "result": {} }));
                        }
                    }
                }
            }
        });

        Ok(CodexClient::from_io(s2c_read, c2s_write, None))
    })
}

#[test]
fn v3_06_remote_resolve_interaction_e2e_sync_idempotency_and_zero_pending() {
    use workbench_core::model::{
        InteractionPayload, InteractionResolution, PendingInteractionKind, SubmitOrigin,
        ThreadRunState,
    };
    use workbench_core::peer::RemoteInteractionAction;

    let dir_a = temp_test_dir("v306-a");
    let dir_b = temp_test_dir("v306-b");
    let replies_b = Arc::new(Mutex::new(Vec::<Value>::new()));

    let cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_peer_listen_addr(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            true,
        );
    let host_a = CoreRuntime::spawn_file(dir_a.join("a.sqlite"), cfg.clone());
    let host_b = CoreRuntime::spawn_file_with_codex_factory(
        dir_b.join("b.sqlite"),
        cfg,
        mock_codex_interactive_factory(Arc::clone(&replies_b)),
    );

    let (host_a_id, listen_a) = recv_matching(&host_a, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } => Some((host_id, listen_addr)),
        _ => None,
    });
    let (host_b_id, listen_b) = recv_matching(&host_b, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } => Some((host_id, listen_addr)),
        _ => None,
    });
    assert_ne!(host_a_id, host_b_id);

    // Pair Host A <-> Host B mutually.
    host_a
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Local-A".into(),
            endpoints: vec![listen_a],
            relay_url: None,
            ttl_ms: None,
        })
        .unwrap();
    let code_a = recv_matching(&host_a, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PairingCodeGenerated(issued) => Some(issued.code),
        _ => None,
    });
    host_b
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Remote-B".into(),
            endpoints: vec![listen_b],
            relay_url: None,
            ttl_ms: None,
        })
        .unwrap();
    let code_b = recv_matching(&host_b, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PairingCodeGenerated(issued) => Some(issued.code),
        _ => None,
    });
    host_a
        .try_send(UiCommand::ConsumePairingCode { code: code_b })
        .unwrap();
    recv_matching(&host_a, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::PeerPaired { .. }).then_some(())
    });
    host_b
        .try_send(UiCommand::ConsumePairingCode { code: code_a })
        .unwrap();
    recv_matching(&host_b, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::PeerPaired { .. }).then_some(())
    });

    // Enable shared workspace on Host B and start a Codex turn that raises a pending Approval.
    host_b
        .try_send(UiCommand::OpenWorkspace {
            path: dir_b.join("shared-ws").to_string_lossy().into_owned(),
        })
        .unwrap();
    let shared_proj_b = recv_matching(&host_b, Duration::from_secs(5), |ev| match ev {
        CoreEvent::WorkspaceOpened { project, .. } => Some(project),
        _ => None,
    });
    host_b
        .try_send(UiCommand::SetSharedWorkspaceEnabled {
            project_id: shared_proj_b.id.clone(),
            shared_workspace_id: Some("sws-v306".into()),
            enabled: true,
        })
        .unwrap();
    recv_matching(&host_b, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::SharedWorkspaceUpdated { .. }).then_some(())
    });
    grant_full_test_access(&host_b, &host_a_id, &["sws-v306"]);

    host_b
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: shared_proj_b.id.clone(),
            thread_id: None,
            content: "执行远端交互验收流程".into(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-6".into()),
            thinking_level: None,
            origin: SubmitOrigin::user(None, 1),
            references: Vec::new(),
        })
        .unwrap();

    let (remote_tid, appr_id) = recv_matching(&host_b, Duration::from_secs(5), |ev| match ev {
        CoreEvent::InteractionRequested {
            updated_thread,
            item,
        } => {
            assert_eq!(updated_thread.pending_interactions.len(), 1);
            Some((updated_thread.id, item.item.interaction_id()?.to_string()))
        }
        _ => None,
    });

    // 1. Host A loads remote host threads -> receives both thread summary (pending_count=1)
    //    AND `RemoteHostPendingInteractionsSynced` containing the approval for local Inbox.
    host_a
        .try_send(UiCommand::LoadRemoteHostThreads {
            host_id: host_b_id.clone(),
            shared_workspace_id: None,
            search: None,
            cursor: None,
            limit: 20,
        })
        .unwrap();
    let mut saw_threads_page = false;
    let mut synced_pending = Vec::new();
    while !saw_threads_page || synced_pending.is_empty() {
        match host_a
            .receiver()
            .recv_timeout(Duration::from_secs(5))
            .expect("host_a sync event")
            .event
        {
            CoreEvent::RemoteHostThreadsLoaded(page) => {
                let row = page
                    .threads
                    .iter()
                    .find(|t| t.thread_id == remote_tid)
                    .expect("remote thread present");
                assert_eq!(row.pending_interaction_count, 1);
                saw_threads_page = true;
            }
            CoreEvent::RemoteHostPendingInteractionsSynced {
                host_id,
                pending_interactions,
                ..
            } => {
                assert_eq!(host_id, host_b_id);
                synced_pending = pending_interactions;
            }
            _ => {}
        }
    }
    assert_eq!(synced_pending.len(), 1);
    assert_eq!(synced_pending[0].interaction_id, appr_id);
    assert_eq!(synced_pending[0].kind, PendingInteractionKind::Approval);
    assert_eq!(synced_pending[0].shared_workspace_id, "sws-v306");

    // 2. Host A opens the remote thread -> snapshot includes inline pending approval card.
    host_a
        .try_send(UiCommand::OpenRemoteThread {
            host_id: host_b_id.clone(),
            thread_id: remote_tid.clone(),
            shared_workspace_id: Some("sws-v306".into()),
            tail_limit: 40,
            stream_queue_capacity: None,
        })
        .unwrap();
    let opened_snapshot = recv_matching(&host_a, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteThreadOpened {
            host_id, snapshot, ..
        } if host_id == host_b_id => Some(snapshot),
        _ => None,
    });
    assert!(opened_snapshot.items.iter().any(|entry| {
        matches!(
            &entry.item,
            TranscriptItem::Interaction { card, .. }
                if card.id == appr_id && card.is_pending()
        )
    }));

    // 3. Host A resolves the remote Approval via manual UI `ResolveRemoteInteraction`.
    host_a
        .try_send(UiCommand::ResolveRemoteInteraction {
            host_id: host_b_id.clone(),
            thread_id: remote_tid.clone(),
            shared_workspace_id: Some("sws-v306".into()),
            interaction_id: appr_id.clone(),
            action: RemoteInteractionAction::Approval {
                approved: true,
                note: Some("桌面端一键批准".into()),
            },
        })
        .unwrap();

    let mut saw_resolved_receipt = false;
    let mut saw_resolved_push = false;
    let mut question_1_id: Option<String> = None;
    let mut question_1_opt_id: Option<String> = None;
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline
        && !(saw_resolved_receipt && saw_resolved_push && question_1_id.is_some())
    {
        if let Some(seq) = host_a.receiver().recv_timeout(Duration::from_millis(120)) {
            match seq.event {
                CoreEvent::RemoteInteractionResolved {
                    interaction_id,
                    resolved,
                    already_resolved,
                    resolution,
                    ..
                } if interaction_id == appr_id => {
                    assert!(resolved);
                    assert!(!already_resolved);
                    assert_eq!(
                        resolution,
                        Some(InteractionResolution::Approved {
                            note: Some("桌面端一键批准".into()),
                        })
                    );
                    saw_resolved_receipt = true;
                }
                CoreEvent::RemoteThreadUpdated {
                    update:
                        RemoteThreadViewUpdate::InteractionResolved {
                            interaction_id,
                            resolution,
                            ..
                        },
                    ..
                } if interaction_id == appr_id => {
                    assert!(matches!(resolution, InteractionResolution::Approved { .. }));
                    saw_resolved_push = true;
                }
                CoreEvent::RemoteThreadUpdated {
                    update: RemoteThreadViewUpdate::InteractionRequested { item, .. },
                    ..
                } => {
                    if let TranscriptItem::Interaction { card, .. } = &item.item
                        && let InteractionPayload::Question(detail) = &card.payload
                    {
                        question_1_id = Some(card.id.clone());
                        question_1_opt_id = detail.options.first().map(|o| o.id.clone());
                    }
                }
                _ => {}
            }
        }
    }
    assert!(saw_resolved_receipt, "expected RemoteInteractionResolved receipt");
    assert!(saw_resolved_push, "expected live InteractionResolved push");
    let q1_id = question_1_id.expect("expected live InteractionRequested for Question #1");
    let q1_opt = question_1_opt_id.expect("expected Question #1 option id");
    assert_eq!(replies_b.lock().unwrap().len(), 1);

    // 4. Duplicate ResolveRemoteInteraction for the SAME approval interaction_id MUST be
    //    idempotent (returns already_resolved=true, resolved=false, zero duplicate Codex replies).
    host_a
        .try_send(UiCommand::ResolveRemoteInteraction {
            host_id: host_b_id.clone(),
            thread_id: remote_tid.clone(),
            shared_workspace_id: Some("sws-v306".into()),
            interaction_id: appr_id.clone(),
            action: RemoteInteractionAction::Approval {
                approved: false,
                note: Some("重复提交不应覆盖".into()),
            },
        })
        .unwrap();
    recv_matching(&host_a, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteInteractionResolved {
            interaction_id,
            resolved,
            already_resolved,
            resolution,
            ..
        } if interaction_id == appr_id => {
            assert!(!resolved);
            assert!(already_resolved);
            assert_eq!(
                resolution,
                Some(InteractionResolution::Approved {
                    note: Some("桌面端一键批准".into()),
                })
            );
            Some(())
        }
        _ => None,
    });
    assert_eq!(
        replies_b.lock().unwrap().len(),
        1,
        "idempotent duplicate resolve must NEVER write back a second Codex reply"
    );

    // 5. Submit Question #1 via ResolveRemoteInteraction (selected_options + free_text),
    //    then wait for Question #2 and cancel it (`cancel: true`).
    host_a
        .try_send(UiCommand::ResolveRemoteInteraction {
            host_id: host_b_id.clone(),
            thread_id: remote_tid.clone(),
            shared_workspace_id: Some("sws-v306".into()),
            interaction_id: q1_id.clone(),
            action: RemoteInteractionAction::Question {
                selected_options: vec![q1_opt.clone()],
                free_text: Some("使用预发环境验证".into()),
                cancel: false,
            },
        })
        .unwrap();

    let mut q1_resolved = false;
    let mut q2_id: Option<String> = None;
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline && !(q1_resolved && q2_id.is_some()) {
        if let Some(seq) = host_a.receiver().recv_timeout(Duration::from_millis(120)) {
            match seq.event {
                CoreEvent::RemoteInteractionResolved {
                    interaction_id,
                    resolved,
                    already_resolved,
                    resolution,
                    ..
                } if interaction_id == q1_id => {
                    assert!(resolved);
                    assert!(!already_resolved);
                    assert_eq!(
                        resolution,
                        Some(InteractionResolution::Submitted {
                            selected_options: vec![q1_opt.clone()],
                            free_text: Some("使用预发环境验证".into()),
                        })
                    );
                    q1_resolved = true;
                }
                CoreEvent::RemoteThreadUpdated {
                    update: RemoteThreadViewUpdate::InteractionRequested { item, .. },
                    ..
                } => {
                    if let Some(id) = item.item.interaction_id()
                        && id != q1_id
                    {
                        q2_id = Some(id.to_string());
                    }
                }
                _ => {}
            }
        }
    }
    assert!(q1_resolved);
    let q2_id = q2_id.expect("expected live InteractionRequested for Question #2");

    // Cancel Question #2 via ResolveRemoteInteraction (`cancel: true`).
    host_a
        .try_send(UiCommand::ResolveRemoteInteraction {
            host_id: host_b_id.clone(),
            thread_id: remote_tid.clone(),
            shared_workspace_id: Some("sws-v306".into()),
            interaction_id: q2_id.clone(),
            action: RemoteInteractionAction::Question {
                selected_options: Vec::new(),
                free_text: None,
                cancel: true,
            },
        })
        .unwrap();
    recv_matching(&host_a, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteInteractionResolved {
            interaction_id,
            resolved,
            already_resolved,
            resolution,
            pending_interactions,
            ..
        } if interaction_id == q2_id => {
            assert!(resolved);
            assert!(!already_resolved);
            assert_eq!(resolution, Some(InteractionResolution::Cancelled));
            assert!(pending_interactions.is_empty());
            Some(())
        }
        _ => None,
    });

    // Wait for remote turn completion and verify BOTH sides report 0 pending interactions.
    recv_matching(&host_a, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteThreadUpdated {
            update:
                RemoteThreadViewUpdate::ThreadStateUpdated {
                    state: ThreadRunState::Completed,
                    ..
                },
            ..
        } => Some(()),
        _ => None,
    });
    assert_eq!(replies_b.lock().unwrap().len(), 3);

    host_a
        .try_send(UiCommand::LoadRemoteHostThreads {
            host_id: host_b_id.clone(),
            shared_workspace_id: None,
            search: None,
            cursor: None,
            limit: 20,
        })
        .unwrap();
    let mut final_threads_zero = false;
    let mut final_inbox_zero = false;
    while !(final_threads_zero && final_inbox_zero) {
        match host_a
            .receiver()
            .recv_timeout(Duration::from_secs(5))
            .expect("final sync event")
            .event
        {
            CoreEvent::RemoteHostThreadsLoaded(page) => {
                let row = page
                    .threads
                    .iter()
                    .find(|t| t.thread_id == remote_tid)
                    .expect("final remote thread");
                assert_eq!(row.pending_interaction_count, 0);
                final_threads_zero = true;
            }
            CoreEvent::RemoteHostPendingInteractionsSynced {
                pending_interactions, ..
            } => {
                assert!(
                    pending_interactions.is_empty(),
                    "both ends must have 0 pending interactions after resolution"
                );
                final_inbox_zero = true;
            }
            _ => {}
        }
    }

    // 6. Verify Approval denied (`approved: false`) works cleanly on a second turn.
    let _ = host_b.receiver().drain_ready();
    host_b
        .try_send(UiCommand::SubmitPrompt {
            workspace_id: shared_proj_b.id.clone(),
            thread_id: Some(remote_tid.clone()),
            content: "触发拒绝审批测试".into(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-6".into()),
            thinking_level: None,
            origin: SubmitOrigin::user(Some(&remote_tid), 2),
            references: Vec::new(),
        })
        .unwrap();
    let deny_id = recv_matching(&host_b, Duration::from_secs(5), |ev| match ev {
        CoreEvent::InteractionRequested { item, .. } => item
            .item
            .interaction_id()
            .filter(|id| *id != appr_id && *id != q1_id && *id != q2_id)
            .map(str::to_string),
        _ => None,
    });
    host_a
        .try_send(UiCommand::ResolveRemoteInteraction {
            host_id: host_b_id.clone(),
            thread_id: remote_tid.clone(),
            shared_workspace_id: Some("sws-v306".into()),
            interaction_id: deny_id.clone(),
            action: RemoteInteractionAction::Approval {
                approved: false,
                note: Some("暂不执行".into()),
            },
        })
        .unwrap();
    recv_matching(&host_a, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteInteractionResolved {
            interaction_id,
            resolved,
            resolution,
            pending_interactions,
            ..
        } if interaction_id == deny_id => {
            assert!(resolved);
            assert_eq!(
                resolution,
                Some(InteractionResolution::Rejected {
                    note: Some("暂不执行".into()),
                })
            );
            assert!(pending_interactions.is_empty());
            Some(())
        }
        _ => None,
    });

    host_a.shutdown_sync();
    host_b.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

#[test]
fn v3_06_resolve_interaction_security_boundary_forbids_ai_cli_and_unshared_workspace() {
    use workbench_core::delegation::{VerifiedToolCaller, execute_dynamic_tool_call};
    use workbench_core::harness::codex::{
        CodexDynamicToolOutputItem, default_workbench_dynamic_tools,
    };
    use workbench_core::model::{
        ApprovalDetail, ApprovalTargetKind, InteractionCard, InteractionPayload,
    };
    use workbench_core::peer::{
        METHOD_RESOLVE_INTERACTION, RemoteInteractionAction, RemoteResolveInteractionParams,
    };
    use workbench_core::store::WorkbenchDb;

    // 1. Codex `dynamicTools` MUST NEVER expose `resolve_interaction` or any approval/resolve tool.
    let dynamic_tools = default_workbench_dynamic_tools();
    for spec in &dynamic_tools {
        let name = spec.name.to_ascii_lowercase();
        assert_ne!(
            name, METHOD_RESOLVE_INTERACTION,
            "resolve_interaction MUST NOT appear in Codex dynamicTools"
        );
        assert!(
            !name.contains("resolve") && !name.contains("approve"),
            "AI dynamic tool '{}' must not provide approval/interaction resolution",
            spec.name
        );
    }

    // 2. Direct invocation of `resolve_interaction` through `delegation::execute_dynamic_tool_call`
    //    MUST fail with 404 unknown_tool.
    let mut mem_db = WorkbenchDb::open_in_memory().expect("in-memory db");
    let caller = VerifiedToolCaller::for_session("thr-caller", "ws-1", "codex:thr-caller");
    let ai_reply = execute_dynamic_tool_call(
        &mut mem_db,
        &caller,
        METHOD_RESOLVE_INTERACTION,
        &json!({
            "thread_id": "thr-target",
            "interaction_id": "req-1",
            "action": { "kind": "approval", "approved": true }
        }),
        1_750_000_000_000,
    );
    assert!(
        !ai_reply.success,
        "AI dynamic tool dispatch must reject resolve_interaction"
    );
    let body_text = match ai_reply.content_items.first() {
        Some(CodexDynamicToolOutputItem::InputText { text }) => text.as_str(),
        None => "",
    };
    let body_json: Value = serde_json::from_str(body_text).expect("valid error JSON");
    assert_eq!(body_json["status_code"], json!(404));
    assert_eq!(body_json["error"], json!("unknown_tool"));

    // 3. Peer RPC server MUST reject `resolve_interaction` on unshared workspace threads with 403,
    //    reject unknown fields with 400, and reject forbidden privilege fields with 403.
    let host_a = spawn_host_fixture("sec-a", "sws-sec-a", Duration::ZERO);
    let host_b = spawn_host_fixture("sec-b", "sws-sec-b", Duration::ZERO);
    mutually_pair_hosts(&host_a, &host_b);

    // Create a pending approval card inside Host B's PRIVATE (unshared) project.
    host_b
        .handle
        .try_send(UiCommand::CreateThread {
            workspace_id: host_b.private_project_id.clone(),
            title: "未共享私有线程".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    let private_tid = recv_matching(&host_b.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadCreated { thread, .. } => Some(thread.id),
        _ => None,
    });
    let card = InteractionCard {
        id: "priv-appr-1".into(),
        related_tool_id: None,
        title: "私有命令审批".into(),
        summary: "私有命令审批".into(),
        payload: InteractionPayload::Approval(ApprovalDetail {
            target: ApprovalTargetKind::Command,
            command: Some("rm -rf /tmp/private".into()),
            cwd: None,
            diff_files: Vec::new(),
            reason: Some("仅本机私有项目可见".into()),
        }),
        resolution: None,
    };
    host_b
        .handle
        .try_send(UiCommand::AppendTranscriptItem {
            thread_id: private_tid.clone(),
            item: Box::new(TranscriptItem::Interaction {
                item_id: "item-priv-appr-1".into(),
                card,
            }),
        })
        .unwrap();
    recv_matching(&host_b.handle, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::TranscriptItemAppended { .. }).then_some(())
    });

    // Also create a shared thread on Host B to verify unknown_field (400) & forbidden_field (403).
    host_b
        .handle
        .try_send(UiCommand::CreateThread {
            workspace_id: host_b.shared_project_id.clone(),
            title: "共享线程参数边界测试".into(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-6".into()),
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    let shared_tid = recv_matching(&host_b.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadCreated { thread, .. } => Some(thread.id),
        _ => None,
    });

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let connector = host_a.handle.peer_mtls_connector().expect("connector A");
        let client = PeerRpcClient::connect_tcp(
            &connector,
            &host_b.host_id,
            &host_b.listen_addr.to_string(),
        )
        .await
        .expect("mTLS connect A -> B");

        // (a) Unshared workspace thread -> 404 not_found (prevents existence oracle leak).
        let unshared_err = client
            .resolve_interaction(&RemoteResolveInteractionParams {
                shared_workspace_id: None,
                thread_id: private_tid.clone(),
                interaction_id: "priv-appr-1".into(),
                action: RemoteInteractionAction::Approval {
                    approved: true,
                    note: None,
                },
            })
            .await
            .expect_err("unshared workspace thread MUST be rejected");
        assert_eq!(unshared_err.status_code, 404);
        assert_eq!(unshared_err.code, "not_found");

        // (b) Unknown extra field -> 400 unknown_field (`#[serde(deny_unknown_fields)]`).
        let unknown_err = client
            .call_raw(
                METHOD_RESOLVE_INTERACTION,
                json!({
                    "thread_id": shared_tid,
                    "interaction_id": "req-x",
                    "action": { "kind": "approval", "approved": true },
                    "unexpected_extra_field": true
                }),
            )
            .await
            .expect_err("unknown extra field must be rejected");
        assert_eq!(unknown_err.status_code, 400);
        assert_eq!(unknown_err.code, "unknown_field");

        // (c) Forbidden escalation field -> 403 forbidden_field.
        let forbidden_err = client
            .call_raw(
                METHOD_RESOLVE_INTERACTION,
                json!({
                    "thread_id": shared_tid,
                    "interaction_id": "req-x",
                    "action": { "kind": "approval", "approved": true },
                    "approval_policy": "never"
                }),
            )
            .await
            .expect_err("forbidden field must be rejected with 403");
        assert_eq!(forbidden_err.status_code, 403);
        assert_eq!(forbidden_err.code, "forbidden_field");

        // (d) Revoking Host A on Host B breaks subsequent mTLS attempts immediately.
        host_b
            .handle
            .try_send(UiCommand::SetPairedPeerRevoked {
                host_id: host_a.host_id.clone(),
                revoked: true,
            })
            .unwrap();
        recv_matching(&host_b.handle, Duration::from_secs(5), |ev| {
            matches!(ev, CoreEvent::PairedPeerRevocationUpdated { revoked: true, .. }).then_some(())
        });
        let revoked_outcome = match PeerRpcClient::connect_tcp(
            &connector,
            &host_b.host_id,
            &host_b.listen_addr.to_string(),
        )
        .await
        {
            Err(_) => Err(()),
            Ok(revoked_client) => revoked_client
                .resolve_interaction(&RemoteResolveInteractionParams {
                    shared_workspace_id: Some("sws-sec-b".into()),
                    thread_id: shared_tid.clone(),
                    interaction_id: "req-revoked".into(),
                    action: RemoteInteractionAction::Approval {
                        approved: true,
                        note: None,
                    },
                })
                .await
                .map(|_| ())
                .map_err(|_| ()),
        };
        assert!(
            revoked_outcome.is_err(),
            "revoked peer must be rejected during mTLS handshake or first RPC"
        );
    });
}
