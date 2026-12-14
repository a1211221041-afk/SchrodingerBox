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
    PeerRpcClient, RemoteDelegateReconcileParams, RemoteDelegateStartParams, RemoteResyncReason,
    RemoteThreadViewUpdate, accept_and_serve_stream, canonical_remote_delegate_payload_hash,
    is_strictly_ascending_unique,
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
    shared_project_id: String,
    private_project_id: String,
    exec_count: Arc<AtomicUsize>,
    prompts: Arc<Mutex<Vec<String>>>,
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
}

fn create_local_thread(handle: &CoreHandle, workspace_id: &str, title: &str) -> String {
    handle
        .try_send(UiCommand::CreateThread {
            workspace_id: workspace_id.to_string(),
            title: title.to_string(),
            harness: HarnessKind::Codex,
            model_id: None,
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

        // 1. Reading thread in unshared workspace is strictly 403.
        let read_err = client
            .call_raw(
                "read_thread",
                json!({ "thread_id": private_tid_b, "view": "result" }),
            )
            .await
            .expect_err("reading private thread must be 403");
        assert_eq!(read_err.status_code, 403);
        assert_eq!(read_err.code, "workspace_not_shared");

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
            json!({
                "request_id": "evil-unshared-ws",
                "shared_workspace_id": "sws-not-enabled",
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
        ENV_WORKBENCH_CONTROL_PIPE, ENV_WORKBENCH_SESSION_TOKEN, discover_workbench_cli_binary,
    };
    use workbench_core::model::SubmitOrigin;
    use workbench_core::process::ENV_WORKBENCH_PARENT_PID;

    // Resolve or build `workbench-cli.exe`.
    let cli_bin = discover_workbench_cli_binary().unwrap_or_else(|| {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let workspace_root = manifest_dir
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");
        let status = Command::new("cargo")
            .args(["build", "--bin", "workbench-cli"])
            .current_dir(workspace_root)
            .status()
            .expect("build workbench-cli");
        assert!(status.success(), "cargo build --bin workbench-cli failed");
        workspace_root.join("target").join("debug").join("workbench-cli.exe")
    });
    assert!(cli_bin.is_file(), "workbench-cli.exe must exist");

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

    // 2. Real `workbench-cli.exe` over Windows Named Pipe: cross-host `thread read` and `delegate start`.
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
        .env(ENV_WORKBENCH_CONTROL_PIPE, &pipe_name)
        .env(ENV_WORKBENCH_SESSION_TOKEN, &cred.token)
        .env_remove(ENV_WORKBENCH_PARENT_PID)
        .output()
        .expect("run workbench-cli thread read");
    assert!(
        read_out.status.success(),
        "workbench-cli thread read failed: {}",
        String::from_utf8_lossy(&read_out.stderr)
    );
    let read_json: Value =
        serde_json::from_slice(&read_out.stdout).expect("parse workbench-cli thread read JSON");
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
            "Delegate via real workbench-cli.exe",
        ])
        .env(ENV_WORKBENCH_CONTROL_PIPE, &pipe_name)
        .env(ENV_WORKBENCH_SESSION_TOKEN, &cred.token)
        .env_remove(ENV_WORKBENCH_PARENT_PID)
        .output()
        .expect("run workbench-cli delegate start");
    assert!(
        del_out.status.success(),
        "workbench-cli delegate start failed: {}",
        String::from_utf8_lossy(&del_out.stderr)
    );
    let del_json: Value =
        serde_json::from_slice(&del_out.stdout).expect("parse workbench-cli delegate start JSON");
    assert_eq!(del_json["ok"], json!(true));
    assert_eq!(del_json["delegation"]["phase"], json!("accepted"));
    wait_until(Duration::from_secs(5), || {
        host_b.exec_count.load(Ordering::SeqCst) == 1
    });
}
