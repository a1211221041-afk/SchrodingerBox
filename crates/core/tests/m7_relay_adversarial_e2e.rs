//! M7-03 & M7-04 Malicious-Relay Adversarial Security & Dual Symmetric-NAT E2E Integration Tests.
//!
//! Verifies all four adversarial relay threat models and the complete dual symmetric-NAT closure:
//! 1. **Eavesdropping relay**: transparent capturing relay records every forwarded binary frame
//!    across A <-> B delegation and cross-host `thread read`; asserts >0 ciphertext bytes forwarded,
//!    zero plaintext sentinel leakage (prompts, replies, shared workspace IDs, thread IDs, RPC
//!    method names), and verifies `/tunnel/<id>` passes token via `x-workbench-tunnel-token` header
//!    with zero `?token=` query leakage (`R-028`).
//! 2. **Tampering & MITM certificate-substitution relay**:
//!    - (A) Flipping a single bit in an active inner mTLS tunnel causes immediate TLS AEAD failure
//!      and disconnect with zero business RPC execution on the target host;
//!    - (B) A MITM relay responding to `/dial/<target>` with an attacker's self-signed certificate
//!      is immediately rejected by pinned DER SHA-256 verification (`PeerError::TrustRejected`).
//! 3. **Replay attacks**:
//!    - (A) Replaying a captured `/register` Ed25519 `RegisterProof` is rejected by `workbench-relay`
//!      with `4001` (`AUTH_FAILED`);
//!    - (B) Forcing session resumption + 0-RTT early data on a client reconnecting through
//!      `workbench-relay` still results in inner `HandshakeKind::Full` and `!is_early_data_accepted()`;
//!    - (C) Replaying a captured inner TLS 1.3 application-data record frame into the tunnel triggers
//!      AEAD decryption failure / disconnect without re-executing the RPC.
//! 4. **Routing-slot preemption**:
//!    - An attacker signing a registration for an online host's `host_id` with a different Ed25519
//!      key is rejected with `4003` (`SLOT_OCCUPIED`), while a legitimate peer subsequently completes
//!      inner mTLS RPC through that preserved slot.
//! 5. **Dual symmetric-NAT (direct disabled) over real TLS WSS `workbench-relay` + direct fallback**:
//!    - Two `CoreRuntime` instances with `peer_listen_addr = None` and `peer_disable_direct_for_test = true`
//!      pair via `wbpair1:` codes carrying `relay_url` (empty `endpoints`), register online on real
//!      TLS WSS `workbench-relay`, and execute: A -> B & B -> A symmetric delegation + cross-host
//!      Watch terminal callback (`SubmitOrigin::WatchWake`), cross-host `thread read` (`result` /
//!      `messages`), cross-host drag-drop reference `thread://<host>/<id>` (`SendRemoteThreadPrompt`
//!      & `ExtractThreadReferenceExcerpt`), disconnect reconciliation anti-rerun, live
//!      `PeerTransportKind::Relay` reporting, and automatic fallback from unreachable direct endpoint
//!      to Relay.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use rcgen::{CertificateParams, KeyPair, PKCS_ED25519};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use rustls::HandshakeKind;
use rustls::client::Resumption;
use rustls_pki_types::CertificateDer;
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::{WebSocketStream, accept_hdr_async, client_async};
use workbench_core::command::{
    CodexClientFactory, CoreEvent, CoreHandle, CoreRuntime, CoreRuntimeConfig, UiCommand,
};
use workbench_core::control::{ControlRequest, ControlResponse, SessionControlCommand};
use workbench_core::delegation::{
    DelegationPhase, RegisterDelegationRequest, mark_dispatching, register_delegation,
};
use workbench_core::harness::codex::CodexClient;
use workbench_core::model::{HarnessKind, PeerTransportKind, ThreadReference};
use workbench_core::peer::{
    HEADER_TUNNEL_TOKEN, HostIdentity, LivePeerTrustStore, PeerError, PeerMtlsAcceptor,
    RelayRegistrationState, RelayTlsConfig, TrustedPeer,
    build_mtls_client_config, canonical_remote_delegate_payload_hash, decode_pairing_code,
    dial_peer_via_relay, open_relay_dial_stream, peer_server_name,
};
use workbench_core::store::{WorkbenchDb, unix_epoch_ms};
use workbench_core::watch::{WatchListFilter, WatchState};
use workbench_relay::{
    ControlClientMessage, ControlServerMessage, RelayConfig, RelayHandle, RelayServer,
    RelayTlsMode, TunnelControlMessage, build_client_config_with_root_cert, close_codes,
    encode_b64, load_server_config_from_pem_bytes, parse_request_route, sign_register_challenge,
};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_test_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "wb-m7-relay-{tag}-{}-{seq}-{nanos}",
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

/// Deterministic mock stdio Codex server with customizable reply sentinel prefix.
fn mock_codex_factory(
    tag: &'static str,
    reply_sentinel: &'static str,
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
                        let reply_text = format!("[{tag} {reply_sentinel} #{turn_seq}] echo: {text}");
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
        thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for condition after {timeout:?}");
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Spawns a real TLS WSS `workbench-relay` bound on `127.0.0.1:0` with a fresh self-signed X.509
/// cert valid for `127.0.0.1` / `localhost`.
async fn spawn_real_wss_relay() -> (RelayHandle, String, Vec<u8>) {
    let key_pair = KeyPair::generate_for(&PKCS_ED25519).expect("generate relay tls key");
    let params = CertificateParams::new(vec!["127.0.0.1".to_string(), "localhost".to_string()])
        .expect("cert params");
    let cert = params.self_signed(&key_pair).expect("self-signed cert");
    let cert_pem = cert.pem();
    let key_pem = key_pair.serialize_pem();
    let cert_der = cert.der().as_ref().to_vec();

    let server_tls = load_server_config_from_pem_bytes(cert_pem.as_bytes(), key_pem.as_bytes())
        .expect("load relay tls server config");
    let mut cfg = RelayConfig::new(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        "127.0.0.1",
        RelayTlsMode::Rustls(server_tls),
    );
    cfg.rate_limit_bytes_per_sec = 0; // unlimited in functional/security tests
    let handle = RelayServer::spawn(cfg).await.expect("spawn real wss relay");
    let relay_url = format!("wss://127.0.0.1:{}", handle.local_addr().port());
    (handle, relay_url, cert_der)
}

struct RelayHostFixture {
    handle: CoreHandle,
    db_path: PathBuf,
    host_id: String,
    shared_ws_id: String,
    shared_project_id: String,
    exec_count: Arc<AtomicUsize>,
    prompts: Arc<Mutex<Vec<String>>>,
}

fn grant_full_relay_test_access(handle: &CoreHandle, peer_id: &str, shared_ws_ids: &[&str]) {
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
    let mut allowed_models = std::collections::BTreeMap::new();
    allowed_models.insert(HarnessKind::Codex, vec!["gpt-6".into(), "gpt-5.4".into()]);
    allowed_models.insert(HarnessKind::Pi, vec!["gpt-6".into(), "gpt-5.4".into()]);
    allowed_models.insert(HarnessKind::Agy, vec!["gpt-6".into(), "gpt-5.4".into()]);
    handle
        .try_send(UiCommand::UpdatePeerGrant {
            peer_id: peer_id.to_string(),
            expected_version: existing_version,
            draft: workbench_core::peer::PeerGrantDraft {
                allowed_workspace_ids: shared_ws_ids.iter().map(|s| (*s).to_string()).collect(),
                allowed_harnesses: vec![HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy],
                allowed_models,
                capabilities: workbench_core::peer::PeerCapabilities::full_for_tests(),
                expires_at_ms: None,
            },
        })
        .unwrap();
    recv_matching(handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerGrantUpdated { grant } if grant.peer_id == peer_id => Some(()),
        _ => None,
    });
}

fn spawn_relay_only_host(
    label: &'static str,
    reply_sentinel: &'static str,
    shared_ws_id: &str,
    relay_url: &str,
    relay_tls: RelayTlsConfig,
    disable_direct: bool,
    turn_delay: Duration,
) -> RelayHostFixture {
    let dir = temp_test_dir(label);
    let db_path = dir.join("workbench.sqlite");
    let exec_count = Arc::new(AtomicUsize::new(0));
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let codex_factory = mock_codex_factory(
        label,
        reply_sentinel,
        Arc::clone(&exec_count),
        Arc::clone(&prompts),
        turn_delay,
    );
    let cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_peer_relay_url(Some(relay_url.to_string()), relay_tls)
        .with_peer_disable_direct_for_test(disable_direct);
    let handle = CoreRuntime::spawn_file_with_codex_factory(db_path.clone(), cfg, codex_factory);

    wait_until(Duration::from_secs(8), || {
        matches!(handle.peer_relay_state(), RelayRegistrationState::Registered { .. })
    });
    let host_id = handle
        .host_identity_summary()
        .expect("host identity initialized")
        .host_id;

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

    RelayHostFixture {
        handle,
        db_path,
        host_id,
        shared_ws_id: shared_ws_id.to_string(),
        shared_project_id: shared_proj.id,
        exec_count,
        prompts,
    }
}

fn mutually_pair_via_relay_codes(a: &RelayHostFixture, b: &RelayHostFixture, expected_relay_url: &str) {
    a.handle
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "NAT Host A".into(),
            endpoints: Vec::new(),
            relay_url: None, // must auto-populate from persisted local peer_relay_url
            ttl_ms: Some(120_000),
        })
        .unwrap();
    let issued_a = recv_matching(&a.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PairingCodeGenerated(issued) => Some(issued),
        _ => None,
    });
    let decoded_a = decode_pairing_code(&issued_a.code).expect("decode pairing code A");
    assert!(
        decoded_a.endpoints.is_empty(),
        "symmetric-NAT pairing code must have empty direct endpoints"
    );
    assert_eq!(decoded_a.relay_url.as_deref(), Some(expected_relay_url));

    b.handle
        .try_send(UiCommand::ConsumePairingCode {
            code: issued_a.code,
        })
        .unwrap();
    let _ = recv_matching(&b.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerPaired { peer, .. } if peer.host_id == a.host_id => Some(peer),
        _ => None,
    });

    b.handle
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "NAT Host B".into(),
            endpoints: Vec::new(),
            relay_url: None,
            ttl_ms: Some(120_000),
        })
        .unwrap();
    let issued_b = recv_matching(&b.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PairingCodeGenerated(issued) => Some(issued),
        _ => None,
    });
    let decoded_b = decode_pairing_code(&issued_b.code).expect("decode pairing code B");
    assert!(decoded_b.endpoints.is_empty());
    assert_eq!(decoded_b.relay_url.as_deref(), Some(expected_relay_url));

    a.handle
        .try_send(UiCommand::ConsumePairingCode {
            code: issued_b.code,
        })
        .unwrap();
    let _ = recv_matching(&a.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerPaired { peer, .. } if peer.host_id == b.host_id => Some(peer),
        _ => None,
    });

    grant_full_relay_test_access(&a.handle, &b.host_id, &[a.shared_ws_id.as_str()]);
    grant_full_relay_test_access(&b.handle, &a.host_id, &[b.shared_ws_id.as_str()]);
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
            Duration::from_secs(12),
        )
        .expect("control call ok");
    match resp {
        ControlResponse::SessionToolResult(reply) => (reply.ok, reply.status_code, reply.body),
        other => panic!("unexpected control response: {other:?}"),
    }
}

// =============================================================================
// Adversarial Programmable Relay Harness (Eavesdrop / Tamper / Replay / MITM)
// =============================================================================

#[derive(Clone)]
enum AdversarialBehavior {
    /// Transparently records every forwarded binary frame (both directions) and tunnel upgrade URIs/headers.
    Eavesdrop {
        captured_bytes: Arc<Mutex<Vec<u8>>>,
        tunnel_requests: Arc<Mutex<Vec<(String, bool)>>>,
    },
    /// Flips 1 bit in the next dialer->host binary frame once `armed` is toggled `true`.
    TamperDialerFrames {
        armed: Arc<AtomicBool>,
        tampered_count: Arc<AtomicUsize>,
    },
    /// Once `armed` is `true`, forwards the next dialer->host binary frame AND immediately replays
    /// an exact duplicate of that ciphertext frame into the same TLS 1.3 tunnel.
    ReplayDialerFrame {
        armed: Arc<AtomicBool>,
        replayed_count: Arc<AtomicUsize>,
    },
    /// Ignores the real target host and responds directly to `/dial/<host>` with an attacker's
    /// self-signed certificate inside the inner mTLS handshake.
    MitmReplaceCert {
        attacker_identity: HostIdentity,
        trust_store: Arc<LivePeerTrustStore>,
    },
}

struct AdversarialRelayHandle {
    url: String,
    shutdown_tx: watch::Sender<bool>,
}

impl Drop for AdversarialRelayHandle {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

type AdversarialSlotMap = Arc<Mutex<HashMap<String, mpsc::UnboundedSender<(String, String)>>>>;
type AdversarialPendingMap = Arc<Mutex<HashMap<String, oneshot::Sender<WebSocketStream<TcpStream>>>>>;

async fn spawn_adversarial_relay(behavior: AdversarialBehavior) -> AdversarialRelayHandle {
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("bind adversarial relay");
    let local_addr = listener.local_addr().unwrap();
    let url = format!("ws://127.0.0.1:{}", local_addr.port());
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

    let slots: AdversarialSlotMap = Arc::new(Mutex::new(HashMap::new()));
    let pending: AdversarialPendingMap = Arc::new(Mutex::new(HashMap::new()));
    let next_tid = Arc::new(AtomicU64::new(1));

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => break,
                accepted = listener.accept() => {
                    let Ok((tcp, _)) = accepted else { break };
                    let _ = tcp.set_nodelay(true);
                    let behavior_c = behavior.clone();
                    let slots_c = Arc::clone(&slots);
                    let pending_c = Arc::clone(&pending);
                    let next_tid_c = Arc::clone(&next_tid);
                    tokio::spawn(async move {
                        handle_adversarial_conn(tcp, behavior_c, slots_c, pending_c, next_tid_c).await;
                    });
                }
            }
        }
    });

    AdversarialRelayHandle { url, shutdown_tx }
}

async fn handle_adversarial_conn(
    tcp: TcpStream,
    behavior: AdversarialBehavior,
    slots: AdversarialSlotMap,
    pending: AdversarialPendingMap,
    next_tid: Arc<AtomicU64>,
) {
    let mut uri_captured = String::new();
    let mut has_token_header = false;
    let mut parsed_route = None;
    let ws_res = accept_hdr_async(
        tcp,
        |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
            uri_captured = req.uri().to_string();
            has_token_header = req.headers().contains_key(HEADER_TUNNEL_TOKEN);
            parsed_route = parse_request_route(&uri_captured, req.headers()).ok();
            Ok(resp)
        },
    )
    .await;
    let Ok(mut ws) = ws_res else { return };
    let Some(route) = parsed_route else { return };

    match route {
        workbench_relay::RelayRoute::Register => {
            let challenge_b64 = encode_b64(&[0x5Au8; 32]);
            let ch = ControlServerMessage::RegisterChallenge {
                relay_host: "127.0.0.1".into(),
                challenge_b64,
                issued_at_ms: 1,
                timeout_secs: 10,
            };
            if ws
                .send(Message::Text(serde_json::to_string(&ch).unwrap().into()))
                .await
                .is_err()
            {
                return;
            }
            let Some(Ok(Message::Text(txt))) = ws.next().await else {
                return;
            };
            let Ok(ControlClientMessage::RegisterProof(proof)) =
                serde_json::from_str::<ControlClientMessage>(txt.as_str())
            else {
                return;
            };
            let host_id = proof.host_id;
            let (tx, mut rx) = mpsc::unbounded_channel::<(String, String)>();
            slots.lock().unwrap().insert(host_id.clone(), tx);
            let ack = ControlServerMessage::RegisterAck {
                host_id: host_id.clone(),
                heartbeat_interval_secs: 30,
                max_tunnels_per_slot: 32,
                max_frame_bytes: 256 * 1024,
            };
            if ws
                .send(Message::Text(serde_json::to_string(&ack).unwrap().into()))
                .await
                .is_err()
            {
                return;
            }

            loop {
                tokio::select! {
                    maybe_inc = rx.recv() => {
                        let Some((tunnel_id, tunnel_token)) = maybe_inc else { break };
                        let msg = ControlServerMessage::IncomingTunnel {
                            tunnel_id,
                            tunnel_token,
                            expires_in_secs: 10,
                        };
                        if ws.send(Message::Text(serde_json::to_string(&msg).unwrap().into())).await.is_err() {
                            break;
                        }
                    }
                    inbound = ws.next() => {
                        match inbound {
                            Some(Ok(Message::Ping(p))) => {
                                let _ = ws.send(Message::Pong(p)).await;
                            }
                            Some(Ok(Message::Pong(_))) => {}
                            Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                            _ => {}
                        }
                    }
                }
            }
            slots.lock().unwrap().remove(&host_id);
        }
        workbench_relay::RelayRoute::TunnelAttach { tunnel_id, .. } => {
            if let AdversarialBehavior::Eavesdrop { tunnel_requests, .. } = &behavior {
                tunnel_requests
                    .lock()
                    .unwrap()
                    .push((uri_captured, has_token_header));
            }
            let sender = pending.lock().unwrap().remove(&tunnel_id);
            if let Some(tx) = sender {
                let _ = tx.send(ws);
            }
        }
        workbench_relay::RelayRoute::Dial { target_host_id } => {
            let seq = next_tid.fetch_add(1, Ordering::Relaxed);
            let tunnel_id = format!("{seq:032x}");
            let ready = serde_json::to_string(&TunnelControlMessage::Ready {
                tunnel_id: tunnel_id.clone(),
            })
            .unwrap();

            if let AdversarialBehavior::MitmReplaceCert {
                attacker_identity,
                trust_store,
            } = behavior
            {
                let _ = ws.send(Message::Text(ready.into())).await;
                let opaque = workbench_core::peer::WsOpaqueStream::new(ws);
                let acceptor = PeerMtlsAcceptor::new(&attacker_identity, trust_store).unwrap();
                // Client MUST reject attacker's certificate due to pinned SHA-256 mismatch.
                let _ = acceptor.accept(opaque).await;
                return;
            }

            let ctrl_tx = slots.lock().unwrap().get(&target_host_id).cloned();
            let Some(ctrl_tx) = ctrl_tx else {
                let _ = ws
                    .close(Some(CloseFrame {
                        code: close_codes::SLOT_NOT_FOUND.into(),
                        reason: "slot not found".into(),
                    }))
                    .await;
                return;
            };
            let (attach_tx, attach_rx) = oneshot::channel();
            pending.lock().unwrap().insert(tunnel_id.clone(), attach_tx);
            let _ = ctrl_tx.send((tunnel_id.clone(), format!("tok-{seq:016x}")));

            let Ok(Ok(mut host_ws)) =
                tokio::time::timeout(Duration::from_secs(5), attach_rx).await
            else {
                return;
            };
            if ws.send(Message::Text(ready.clone().into())).await.is_err()
                || host_ws.send(Message::Text(ready.into())).await.is_err()
            {
                return;
            }

            let (mut d_sink, mut d_stream) = ws.split();
            let (mut h_sink, mut h_stream) = host_ws.split();

            let b_d2h = behavior.clone();
            let d2h = async move {
                while let Some(Ok(msg)) = d_stream.next().await {
                    match msg {
                        Message::Binary(mut data) => match &b_d2h {
                            AdversarialBehavior::Eavesdrop { captured_bytes, .. } => {
                                captured_bytes.lock().unwrap().extend_from_slice(data.as_ref());
                                if h_sink.send(Message::Binary(data)).await.is_err() {
                                    break;
                                }
                            }
                            AdversarialBehavior::TamperDialerFrames {
                                armed,
                                tampered_count,
                            } => {
                                if armed.load(Ordering::Acquire) && !data.is_empty() {
                                    let mut mutated = data.to_vec();
                                    let mid = mutated.len() / 2;
                                    mutated[mid] ^= 0x40;
                                    tampered_count.fetch_add(1, Ordering::AcqRel);
                                    data = mutated.into();
                                }
                                if h_sink.send(Message::Binary(data)).await.is_err() {
                                    break;
                                }
                            }
                            AdversarialBehavior::ReplayDialerFrame {
                                armed,
                                replayed_count,
                            } => {
                                let should_replay = armed.swap(false, Ordering::AcqRel);
                                let copy = data.clone();
                                if h_sink.send(Message::Binary(data)).await.is_err() {
                                    break;
                                }
                                if should_replay {
                                    replayed_count.fetch_add(1, Ordering::AcqRel);
                                    // Immediately replay identical TLS 1.3 ciphertext record.
                                    let _ = h_sink.send(Message::Binary(copy)).await;
                                }
                            }
                            AdversarialBehavior::MitmReplaceCert { .. } => break,
                        },
                        Message::Close(_) => {
                            let _ = h_sink.close().await;
                            break;
                        }
                        _ => {}
                    }
                }
            };

            let b_h2d = behavior.clone();
            let h2d = async move {
                while let Some(Ok(msg)) = h_stream.next().await {
                    match msg {
                        Message::Binary(data) => {
                            if let AdversarialBehavior::Eavesdrop { captured_bytes, .. } = &b_h2d {
                                captured_bytes.lock().unwrap().extend_from_slice(data.as_ref());
                            }
                            if d_sink.send(Message::Binary(data)).await.is_err() {
                                break;
                            }
                        }
                        Message::Close(_) => {
                            let _ = d_sink.close().await;
                            break;
                        }
                        _ => {}
                    }
                }
            };

            tokio::select! {
                _ = d2h => {}
                _ = h2d => {}
            }
        }
    }
}

// =============================================================================
// 1. Eavesdropping Relay Test (Zero Plaintext Visibility + Header Token Hygiene)
// =============================================================================

#[test]
fn malicious_eavesdropping_relay_sees_zero_plaintext_across_bidirectional_delegation_and_read() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let captured_bytes = Arc::new(Mutex::new(Vec::<u8>::new()));
    let tunnel_requests = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));
    let relay = rt.block_on(spawn_adversarial_relay(AdversarialBehavior::Eavesdrop {
        captured_bytes: Arc::clone(&captured_bytes),
        tunnel_requests: Arc::clone(&tunnel_requests),
    }));

    const PROMPT_SENTINEL_AB: &str = "SECRET_PROMPT_SENTINEL_M7_ALPHA_9981";
    const REPLY_SENTINEL_B: &str = "SECRET_REPLY_SENTINEL_M7_BETA_7742";
    const PROMPT_SENTINEL_BA: &str = "SECRET_PROMPT_SENTINEL_M7_REVERSE_5531";
    const REPLY_SENTINEL_A: &str = "SECRET_REPLY_SENTINEL_M7_GAMMA_3319";
    const SWS_A: &str = "sws-secret-m7-alpha";
    const SWS_B: &str = "sws-secret-m7-beta";

    let host_a = spawn_relay_only_host(
        "eavesdrop-a",
        REPLY_SENTINEL_A,
        SWS_A,
        &relay.url,
        RelayTlsConfig::SystemRoots,
        true,
        Duration::from_millis(20),
    );
    let host_b = spawn_relay_only_host(
        "eavesdrop-b",
        REPLY_SENTINEL_B,
        SWS_B,
        &relay.url,
        RelayTlsConfig::SystemRoots,
        true,
        Duration::from_millis(20),
    );
    mutually_pair_via_relay_codes(&host_a, &host_b, &relay.url);

    let parent_a = create_local_thread(&host_a.handle, &host_a.shared_project_id, "Parent A");
    let parent_b = create_local_thread(&host_b.handle, &host_b.shared_project_id, "Parent B");

    // A -> B delegation
    let (ok, status, body_ab) = invoke_session_tool(
        &host_a.handle,
        &parent_a,
        SessionControlCommand::DelegateStart,
        json!({
            "request_id": "req-eavesdrop-ab",
            "target_host_id": host_b.host_id,
            "workspace_id": SWS_B,
            "harness": "codex",
            "prompt": format!("Please inspect {PROMPT_SENTINEL_AB}"),
            "watch": true,
            "watch_timeout_ms": 15000
        }),
    );
    assert!(ok && status == 200, "A->B delegation failed: {body_ab}");
    let child_b = body_ab["remote_child_thread_id"]
        .as_str()
        .expect("child_b")
        .to_string();

    wait_until(Duration::from_secs(6), || {
        host_b.exec_count.load(Ordering::SeqCst) >= 1
    });
    wait_until(Duration::from_secs(6), || {
        let (ok, _, read_body) = invoke_session_tool(
            &host_a.handle,
            &parent_a,
            SessionControlCommand::ThreadRead,
            json!({
                "host_id": host_b.host_id,
                "thread_id": child_b,
                "view": "result"
            }),
        );
        ok && read_body["result"]["content"]
            .as_str()
            .is_some_and(|c| c.contains(REPLY_SENTINEL_B) && c.contains(PROMPT_SENTINEL_AB))
    });

    // B -> A reverse delegation + read
    let (ok, status, body_ba) = invoke_session_tool(
        &host_b.handle,
        &parent_b,
        SessionControlCommand::DelegateStart,
        json!({
            "request_id": "req-eavesdrop-ba",
            "target_host_id": host_a.host_id,
            "workspace_id": SWS_A,
            "harness": "codex",
            "prompt": format!("Reverse inspect {PROMPT_SENTINEL_BA}"),
            "watch": false
        }),
    );
    assert!(ok && status == 200, "B->A delegation failed: {body_ba}");
    let child_a = body_ba["remote_child_thread_id"]
        .as_str()
        .expect("child_a")
        .to_string();

    wait_until(Duration::from_secs(6), || {
        let (ok, _, read_body) = invoke_session_tool(
            &host_b.handle,
            &parent_b,
            SessionControlCommand::ThreadRead,
            json!({
                "host_id": host_a.host_id,
                "thread_id": child_a,
                "view": "messages"
            }),
        );
        ok && read_body.to_string().contains(REPLY_SENTINEL_A)
    });

    // Verify R-028 hygiene: every `/tunnel/<id>` request used `x-workbench-tunnel-token` header
    // and NEVER leaked `token=` into the URL query string.
    let tun_reqs = tunnel_requests.lock().unwrap().clone();
    assert!(!tun_reqs.is_empty(), "expected at least one tunnel attach request");
    for (uri, had_hdr) in &tun_reqs {
        assert!(had_hdr, "tunnel attach must carry {HEADER_TUNNEL_TOKEN} header");
        assert!(
            !uri.contains("token="),
            "tunnel attach URI must not expose token in query string: {uri}"
        );
    }

    // Verify zero plaintext leakage across the entire captured relay wire byte stream.
    let wire = captured_bytes.lock().unwrap().clone();
    assert!(
        wire.len() > 2048,
        "expected substantial encrypted traffic through eavesdropping relay, got {} bytes",
        wire.len()
    );

    let forbidden_sentinels: Vec<&str> = vec![
        PROMPT_SENTINEL_AB,
        REPLY_SENTINEL_B,
        PROMPT_SENTINEL_BA,
        REPLY_SENTINEL_A,
        SWS_A,
        SWS_B,
        &child_b,
        &child_a,
        "delegate_start",
        "read_thread",
        "list_threads",
        "thread_send",
        "watch_terminal_callback",
    ];
    for sentinel in forbidden_sentinels {
        assert!(
            !contains_subslice(&wire, sentinel.as_bytes()),
            "CRITICAL: plaintext sentinel '{sentinel}' leaked in eavesdropping relay wire capture!"
        );
    }

    host_a.handle.shutdown();
    host_b.handle.shutdown();
    drop(relay);
}

// =============================================================================
// 2. Tampering Relay & MITM Certificate-Substitution Relay Tests
// =============================================================================

#[test]
fn malicious_tampering_and_mitm_cert_substitution_relay_are_immediately_rejected() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");

    // --- Subcase A: Bit-flip tampering inside an established inner mTLS-over-Relay tunnel ---
    let armed = Arc::new(AtomicBool::new(false));
    let tampered_count = Arc::new(AtomicUsize::new(0));
    let tamper_relay = rt.block_on(spawn_adversarial_relay(
        AdversarialBehavior::TamperDialerFrames {
            armed: Arc::clone(&armed),
            tampered_count: Arc::clone(&tampered_count),
        },
    ));

    let host_a = spawn_relay_only_host(
        "tamper-a",
        "REPLY_A",
        "sws-tamper-a",
        &tamper_relay.url,
        RelayTlsConfig::SystemRoots,
        true,
        Duration::from_millis(10),
    );
    let host_b = spawn_relay_only_host(
        "tamper-b",
        "REPLY_B",
        "sws-tamper-b",
        &tamper_relay.url,
        RelayTlsConfig::SystemRoots,
        true,
        Duration::from_millis(10),
    );
    mutually_pair_via_relay_codes(&host_a, &host_b, &tamper_relay.url);

    let connector_a = host_a
        .handle
        .peer_mtls_connector()
        .expect("connector A");

    rt.block_on(async {
        // Complete legitimate inner mTLS handshake over the relay tunnel first.
        let client = dial_peer_via_relay(
            &connector_a,
            &tamper_relay.url,
            &host_b.host_id,
            &RelayTlsConfig::SystemRoots,
        )
        .await
        .expect("initial inner mTLS handshake should succeed before tampering");

        // Arm the malicious relay to flip 1 bit in the next encrypted application-data frame.
        armed.store(true, Ordering::Release);

        let rpc_res = client
            .delegate_start(&workbench_core::peer::RemoteDelegateStartParams {
                request_id: "req-tampered-001".into(),
                payload_hash: None,
                shared_workspace_id: "sws-tamper-b".into(),
                harness: HarnessKind::Codex,
                prompt: "This tampered frame must NEVER execute".into(),
                parent_thread_id: None,
                model_id: None,
                thinking_level: None,
                references: Vec::new(),
                watch: false,
                watch_timeout_ms: None,
                worktree_branch: None,
                worktree_base_ref: None,
            })
            .await;

        assert!(
            rpc_res.is_err(),
            "tampered mTLS ciphertext frame must fail TLS AEAD and close the tunnel"
        );
        assert!(
            tampered_count.load(Ordering::Acquire) >= 1,
            "expected relay to tamper at least one ciphertext frame"
        );
    });

    // Give target runtime a brief beat to prove the corrupted request was rejected at TLS layer.
    thread::sleep(Duration::from_millis(100));
    assert_eq!(
        host_b.exec_count.load(Ordering::SeqCst),
        0,
        "target host must execute ZERO turns on tampered mTLS frame"
    );
    if let Some(metrics) = host_b.handle.peer_server_metrics() {
        assert_eq!(
            metrics.delegate_start_requests.load(Ordering::Relaxed),
            0,
            "target host Peer RPC layer must never accept tampered frame"
        );
    }

    // --- Subcase B: MITM relay substituting an attacker's certificate for Host B ---
    let attacker_id = HostIdentity::generate_ephemeral().unwrap();
    let mitm_trust = Arc::new(LivePeerTrustStore::new());
    let host_a_summary = host_a.handle.host_identity_summary().unwrap();
    mitm_trust
        .upsert_active_peer(TrustedPeer {
            host_id: host_a_summary.host_id,
            display_name: "Victim A".into(),
            cert_sha256: host_a_summary.cert_sha256,
        })
        .unwrap();

    let mitm_relay = rt.block_on(spawn_adversarial_relay(
        AdversarialBehavior::MitmReplaceCert {
            attacker_identity: attacker_id,
            trust_store: mitm_trust,
        },
    ));

    rt.block_on(async {
        let err = dial_peer_via_relay(
            &connector_a,
            &mitm_relay.url,
            &host_b.host_id,
            &RelayTlsConfig::SystemRoots,
        )
        .await
        .err()
        .expect("MITM certificate substitution MUST fail inner mTLS verification");

        assert!(
            matches!(err, PeerError::TrustRejected(_)),
            "expected PeerError::TrustRejected on MITM cert substitution, got: {err:?}"
        );
    });

    host_a.handle.shutdown();
    host_b.handle.shutdown();
    drop(tamper_relay);
    drop(mitm_relay);
}

// =============================================================================
// 3. Replay Attack Blocking (/register Proof, Session Resumption/0-RTT, TLS Record)
// =============================================================================

#[test]
fn replay_attacks_on_register_proof_and_inner_mtls_traffic_and_resumption_are_blocked() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");

    // --- Subcase A: Replaying a captured /register RegisterProof against real workbench-relay ---
    rt.block_on(async {
        let (relay, relay_url, cert_der) = spawn_real_wss_relay().await;
        let client_tls =
            build_client_config_with_root_cert(CertificateDer::from(cert_der.clone())).unwrap();
        let addr = relay.local_addr();

        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let host_id = workbench_relay::derive_host_id(kp.public_key().as_ref()).unwrap();

        let connect_wss = |path: &str| {
            let tls_cfg = Arc::clone(&client_tls);
            let p = path.to_string();
            async move {
                let tcp = TcpStream::connect(addr).await.unwrap();
                let connector = TlsConnector::from(tls_cfg);
                let sni = rustls_pki_types::ServerName::try_from("127.0.0.1".to_string()).unwrap();
                let tls = connector.connect(sni, tcp).await.unwrap();
                let (ws, _) = client_async(format!("wss://127.0.0.1{p}"), tls)
                    .await
                    .unwrap();
                ws
            }
        };

        // Legitimate registration captures `captured_proof`.
        let mut legit_ws = connect_wss("/register").await;
        let challenge_1 = match legit_ws.next().await.unwrap().unwrap() {
            Message::Text(t) => match serde_json::from_str::<ControlServerMessage>(t.as_str()).unwrap() {
                ControlServerMessage::RegisterChallenge { challenge_b64, .. } => challenge_b64,
                other => panic!("expected RegisterChallenge, got {other:?}"),
            },
            other => panic!("unexpected frame: {other:?}"),
        };
        let captured_proof = sign_register_challenge(&kp, "127.0.0.1", &host_id, &challenge_1).unwrap();
        legit_ws
            .send(Message::Text(
                serde_json::to_string(&ControlClientMessage::RegisterProof(captured_proof.clone()))
                    .unwrap()
                    .into(),
            ))
            .await
            .unwrap();
        match legit_ws.next().await.unwrap().unwrap() {
            Message::Text(t) => {
                assert!(matches!(
                    serde_json::from_str::<ControlServerMessage>(t.as_str()).unwrap(),
                    ControlServerMessage::RegisterAck { .. }
                ));
            }
            other => panic!("expected RegisterAck, got {other:?}"),
        }

        // Attacker replays captured RegisterProof on a fresh /register connection -> MUST get 4001.
        let mut replay_ws = connect_wss("/register").await;
        let _challenge_2 = replay_ws.next().await.unwrap().unwrap();
        replay_ws
            .send(Message::Text(
                serde_json::to_string(&ControlClientMessage::RegisterProof(captured_proof))
                    .unwrap()
                    .into(),
            ))
            .await
            .unwrap();

        let mut saw_4001 = false;
        while let Some(Ok(frame)) = tokio::time::timeout(Duration::from_secs(3), replay_ws.next())
            .await
            .expect("close timeout")
        {
            match frame {
                Message::Close(Some(CloseFrame { code, .. })) => {
                    assert_eq!(u16::from(code), close_codes::AUTH_FAILED);
                    saw_4001 = true;
                    break;
                }
                Message::Text(_) => continue,
                other => panic!("unexpected frame during replay reject: {other:?}"),
            }
        }
        assert!(saw_4001, "replayed /register proof must be rejected with close code 4001");
        drop(legit_ws);

        // --- Subcase B: Eager client enabling session resumption + 0-RTT over real workbench-relay ---
        let id_a = HostIdentity::generate_ephemeral().unwrap();
        let id_b = HostIdentity::generate_ephemeral().unwrap();
        let trust_a = LivePeerTrustStore::new();
        let trust_b = LivePeerTrustStore::new();
        trust_a
            .upsert_active_peer(TrustedPeer {
                host_id: id_b.host_id().into(),
                display_name: "B".into(),
                cert_sha256: id_b.cert_sha256().into(),
            })
            .unwrap();
        trust_b
            .upsert_active_peer(TrustedPeer {
                host_id: id_a.host_id().into(),
                display_name: "A".into(),
                cert_sha256: id_a.cert_sha256().into(),
            })
            .unwrap();

        let relay_tls = RelayTlsConfig::with_pinned_root_der(cert_der);
        let acceptor_b = PeerMtlsAcceptor::new(&id_b, Arc::new(trust_b)).unwrap();

        // Spawn a lightweight host B registration loop over real workbench-relay that accepts 2 tunnels.
        let (b_ready_tx, b_ready_rx) = oneshot::channel::<()>();
        let (handshakes_tx, mut handshakes_rx) = mpsc::unbounded_channel::<Option<HandshakeKind>>();
        let id_b_c = id_b.clone();
        let acceptor_b_c = acceptor_b.clone();
        let relay_url_c = relay_url.clone();
        let relay_tls_c = relay_tls.clone();
        let b_task = tokio::spawn(async move {
            let parsed = workbench_core::peer::ParsedRelayUrl::parse(&relay_url_c).unwrap();
            let tcp = TcpStream::connect(parsed.tcp_connect_target()).await.unwrap();
            let tls_cfg = relay_tls_c.build_client_config().unwrap();
            let tls = TlsConnector::from(tls_cfg)
                .connect(rustls_pki_types::ServerName::try_from("127.0.0.1".to_string()).unwrap(), tcp)
                .await
                .unwrap();
            let (mut ctrl_ws, _) = client_async(parsed.ws_url_for_path("/register"), tls)
                .await
                .unwrap();
            let challenge_b64 = match ctrl_ws.next().await.unwrap().unwrap() {
                Message::Text(t) => match serde_json::from_str::<ControlServerMessage>(t.as_str()).unwrap() {
                    ControlServerMessage::RegisterChallenge { challenge_b64, .. } => challenge_b64,
                    other => panic!("unexpected: {other:?}"),
                },
                other => panic!("unexpected: {other:?}"),
            };
            let (pk, sig) = id_b_c
                .sign_relay_register_challenge("127.0.0.1", &challenge_b64)
                .unwrap();
            let proof = workbench_relay::RegisterProof {
                host_id: id_b_c.host_id().into(),
                public_key_b64: pk,
                signature_b64: sig,
            };
            ctrl_ws
                .send(Message::Text(
                    serde_json::to_string(&ControlClientMessage::RegisterProof(proof))
                        .unwrap()
                        .into(),
                ))
                .await
                .unwrap();
            let _ack = ctrl_ws.next().await.unwrap().unwrap();
            let _ = b_ready_tx.send(());

            for _ in 0..2 {
                let incoming = match ctrl_ws.next().await.unwrap().unwrap() {
                    Message::Text(t) => serde_json::from_str::<ControlServerMessage>(t.as_str()).unwrap(),
                    other => panic!("unexpected: {other:?}"),
                };
                let ControlServerMessage::IncomingTunnel {
                    tunnel_id,
                    tunnel_token,
                    ..
                } = incoming
                else {
                    panic!("expected IncomingTunnel");
                };

                let tcp2 = TcpStream::connect(parsed.tcp_connect_target()).await.unwrap();
                let tls_cfg2 = relay_tls_c.build_client_config().unwrap();
                let tls2 = TlsConnector::from(tls_cfg2)
                    .connect(rustls_pki_types::ServerName::try_from("127.0.0.1".to_string()).unwrap(), tcp2)
                    .await
                    .unwrap();
                use tokio_tungstenite::tungstenite::client::IntoClientRequest;
                use tokio_tungstenite::tungstenite::http::HeaderValue;
                let mut req = parsed
                    .ws_url_for_path(&format!("/tunnel/{tunnel_id}"))
                    .into_client_request()
                    .unwrap();
                req.headers_mut().insert(
                    HEADER_TUNNEL_TOKEN,
                    HeaderValue::from_str(&tunnel_token).unwrap(),
                );
                let (mut data_ws, _) = client_async(req, tls2).await.unwrap();
                let _ready = data_ws.next().await.unwrap().unwrap();
                let opaque = workbench_core::peer::WsOpaqueStream::new(data_ws);
                let mut authed = acceptor_b_c.accept(opaque).await.expect("accept mTLS over relay");
                let _ = handshakes_tx.send(authed.handshake_kind());
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = [0u8; 4];
                let _ = authed.read_exact(&mut buf).await;
                let _ = authed.write_all(b"ok!").await;
                let _ = authed.flush().await;
                let _ = authed.shutdown().await;
            }
        });

        b_ready_rx.await.unwrap();

        // Client deliberately enables in-memory resumption cache & 0-RTT early data across 2 rounds.
        let mut eager_cfg = build_mtls_client_config(&id_a, Arc::new(trust_a), id_b.host_id()).unwrap();
        eager_cfg.resumption = Resumption::in_memory_sessions(16);
        eager_cfg.enable_early_data = true;
        let eager_connector = TlsConnector::from(Arc::new(eager_cfg));

        for _round in 0..2 {
            let opaque = open_relay_dial_stream(&relay_url, id_b.host_id(), &relay_tls)
                .await
                .expect("open relay dial stream");
            let mut tls = eager_connector
                .connect(peer_server_name(id_b.host_id()).unwrap(), opaque)
                .await
                .expect("mTLS connect");
            assert_eq!(
                tls.get_ref().1.handshake_kind(),
                Some(HandshakeKind::Full),
                "inner mTLS over relay MUST enforce Full handshake (no resumption)"
            );
            assert!(
                !tls.get_ref().1.is_early_data_accepted(),
                "inner mTLS over relay MUST reject 0-RTT early data"
            );
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            tls.write_all(b"ping").await.unwrap();
            tls.flush().await.unwrap();
            let mut reply = [0u8; 3];
            tls.read_exact(&mut reply).await.unwrap();
            assert_eq!(&reply, b"ok!");
            assert_eq!(handshakes_rx.recv().await, Some(Some(HandshakeKind::Full)));
        }

        b_task.await.unwrap();
        relay.shutdown().await;
    });

    // --- Subcase C: Replaying a captured inner TLS 1.3 application-data record frame ---
    let armed = Arc::new(AtomicBool::new(false));
    let replayed_count = Arc::new(AtomicUsize::new(0));
    let replay_relay = rt.block_on(spawn_adversarial_relay(
        AdversarialBehavior::ReplayDialerFrame {
            armed: Arc::clone(&armed),
            replayed_count: Arc::clone(&replayed_count),
        },
    ));

    let host_a = spawn_relay_only_host(
        "replay-rec-a",
        "RA",
        "sws-rep-a",
        &replay_relay.url,
        RelayTlsConfig::SystemRoots,
        true,
        Duration::from_millis(5),
    );
    let host_b = spawn_relay_only_host(
        "replay-rec-b",
        "RB",
        "sws-rep-b",
        &replay_relay.url,
        RelayTlsConfig::SystemRoots,
        true,
        Duration::from_millis(5),
    );
    mutually_pair_via_relay_codes(&host_a, &host_b, &replay_relay.url);

    let connector_a = host_a.handle.peer_mtls_connector().unwrap();
    rt.block_on(async {
        let client = dial_peer_via_relay(
            &connector_a,
            &replay_relay.url,
            &host_b.host_id,
            &RelayTlsConfig::SystemRoots,
        )
        .await
        .expect("mTLS over replay relay");

        // Arm single-frame replay on the next encrypted RPC request.
        armed.store(true, Ordering::Release);

        // First call's original ciphertext record succeeds, while the immediately replayed duplicate
        // ciphertext record breaks TLS 1.3 AEAD nonce sequencing and closes the server stream.
        let _first = client
            .list_threads(&workbench_core::peer::ListRemoteThreadsParams {
                shared_workspace_id: Some("sws-rep-b".into()),
                search: None,
                cursor: None,
                limit: Some(10),
            })
            .await;

        assert_eq!(
            replayed_count.load(Ordering::Acquire),
            1,
            "expected replay relay to inject 1 duplicate TLS ciphertext record"
        );

        // Give server reader task a moment to process the replayed record & terminate the connection.
        tokio::time::sleep(Duration::from_millis(80)).await;

        // Subsequent RPC on the same stream MUST fail because TLS AEAD tore down the connection.
        let second = client
            .list_threads(&workbench_core::peer::ListRemoteThreadsParams {
                shared_workspace_id: Some("sws-rep-b".into()),
                search: None,
                cursor: None,
                limit: Some(10),
            })
            .await;
        assert!(
            second.is_err(),
            "connection must be terminated after replayed TLS 1.3 ciphertext record"
        );
    });

    if let Some(metrics) = host_b.handle.peer_server_metrics() {
        assert!(
            metrics.list_threads_requests() <= 1,
            "replayed TLS ciphertext record must NEVER execute list_threads twice (got {})",
            metrics.list_threads_requests()
        );
    }

    host_a.handle.shutdown();
    host_b.handle.shutdown();
    drop(replay_relay);
}

// =============================================================================
// 4. Routing-Slot Preemption Attack Test
// =============================================================================

#[test]
fn routing_slot_preemption_attack_is_blocked_while_legitimate_host_stays_healthy() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let (relay, relay_url, cert_der) = rt.block_on(spawn_real_wss_relay());
    let relay_tls = RelayTlsConfig::with_pinned_root_der(cert_der.clone());

    let host_a = spawn_relay_only_host(
        "preempt-a",
        "PREEMPT_A",
        "sws-preempt-a",
        &relay_url,
        relay_tls.clone(),
        true,
        Duration::from_millis(10),
    );
    let host_b = spawn_relay_only_host(
        "preempt-b",
        "PREEMPT_B",
        "sws-preempt-b",
        &relay_url,
        relay_tls.clone(),
        true,
        Duration::from_millis(10),
    );
    mutually_pair_via_relay_codes(&host_a, &host_b, &relay_url);

    let _t_a = create_local_thread(&host_a.handle, &host_a.shared_project_id, "Slot-A Thread");

    // Attacker uses a DIFFERENT Ed25519 keypair to attempt hijacking Host A's online slot.
    let relay_addr = relay.local_addr();
    let victim_host_id = host_a.host_id.clone();
    rt.block_on(async {
        let client_tls =
            build_client_config_with_root_cert(CertificateDer::from(cert_der)).unwrap();
        let tcp = TcpStream::connect(relay_addr).await.unwrap();
        let tls = TlsConnector::from(client_tls)
            .connect(rustls_pki_types::ServerName::try_from("127.0.0.1".to_string()).unwrap(), tcp)
            .await
            .unwrap();
        let (mut ws, _) = client_async("wss://127.0.0.1/register", tls).await.unwrap();

        let challenge_b64 = match ws.next().await.unwrap().unwrap() {
            Message::Text(t) => match serde_json::from_str::<ControlServerMessage>(t.as_str()).unwrap() {
                ControlServerMessage::RegisterChallenge { challenge_b64, .. } => challenge_b64,
                other => panic!("unexpected: {other:?}"),
            },
            other => panic!("unexpected: {other:?}"),
        };

        let rng = SystemRandom::new();
        let attacker_pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let attacker_kp = Ed25519KeyPair::from_pkcs8(attacker_pkcs8.as_ref()).unwrap();
        let spoof_proof =
            sign_register_challenge(&attacker_kp, "127.0.0.1", &victim_host_id, &challenge_b64)
                .unwrap();
        ws.send(Message::Text(
            serde_json::to_string(&ControlClientMessage::RegisterProof(spoof_proof))
                .unwrap()
                .into(),
        ))
        .await
        .unwrap();

        let mut saw_4003 = false;
        while let Some(Ok(frame)) = tokio::time::timeout(Duration::from_secs(3), ws.next())
            .await
            .expect("close timeout")
        {
            match frame {
                Message::Close(Some(CloseFrame { code, .. })) => {
                    assert_eq!(u16::from(code), close_codes::SLOT_OCCUPIED);
                    saw_4003 = true;
                    break;
                }
                Message::Text(_) => continue,
                other => panic!("unexpected frame: {other:?}"),
            }
        }
        assert!(saw_4003, "slot preemption attempt must be rejected with close code 4003");
    });

    assert!(
        relay.metrics_snapshot().rejected_slot_occupied >= 1,
        "relay metrics must record rejected_slot_occupied >= 1"
    );

    // Legitimate peer Host B can still reach Host A over the preserved slot via inner mTLS RPC.
    host_b
        .handle
        .try_send(UiCommand::LoadRemoteHostThreads {
            host_id: host_a.host_id.clone(),
            shared_workspace_id: Some("sws-preempt-a".into()),
            search: None,
            cursor: None,
            limit: 20,
        })
        .unwrap();
    let page = recv_matching(&host_b.handle, Duration::from_secs(6), |ev| match ev {
        CoreEvent::RemoteHostThreadsLoaded(p) if p.host_id == host_a.host_id => Some(p),
        _ => None,
    });
    assert!(
        page.threads.iter().any(|t| t.title == "Slot-A Thread"),
        "legitimate Host A slot must remain healthy after blocked preemption"
    );

    host_a.handle.shutdown();
    host_b.handle.shutdown();
    rt.block_on(relay.shutdown());
}

// =============================================================================
// 5. Dual Symmetric-NAT Relay-Only Full Bidirectional Closure + Direct Fallback
// =============================================================================

#[test]
fn dual_symmetric_nat_relay_only_full_bidirectional_closure_and_direct_fallback() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let (relay, relay_url, cert_der) = rt.block_on(spawn_real_wss_relay());
    let relay_tls = RelayTlsConfig::with_pinned_root_der(cert_der);

    let host_a = spawn_relay_only_host(
        "nat-a",
        "NAT_REPLY_A",
        "sws-nat-a",
        &relay_url,
        relay_tls.clone(),
        true,
        Duration::from_millis(25),
    );
    let host_b = spawn_relay_only_host(
        "nat-b",
        "NAT_REPLY_B",
        "sws-nat-b",
        &relay_url,
        relay_tls.clone(),
        true,
        Duration::from_millis(25),
    );
    mutually_pair_via_relay_codes(&host_a, &host_b, &relay_url);

    // Confirm zero direct TCP servers and 2 registered slots on real TLS WSS workbench-relay.
    assert!(host_a.handle.peer_server_addr().is_none());
    assert!(host_b.handle.peer_server_addr().is_none());
    assert_eq!(relay.metrics_snapshot().active_slots, 2);

    let parent_a = create_local_thread(&host_a.handle, &host_a.shared_project_id, "NAT Parent A");
    let parent_b = create_local_thread(&host_b.handle, &host_b.shared_project_id, "NAT Parent B");

    // 1. A -> B delegation with Watch callback over real TLS WSS Relay.
    let (ok, status, body_ab) = invoke_session_tool(
        &host_a.handle,
        &parent_a,
        SessionControlCommand::DelegateStart,
        json!({
            "request_id": "req-nat-ab-001",
            "target_host_id": host_b.host_id,
            "workspace_id": "sws-nat-b",
            "harness": "codex",
            "prompt": "Run symmetric NAT task on B",
            "watch": true,
            "watch_timeout_ms": 15000
        }),
    );
    assert!(ok && status == 200, "A->B NAT delegation failed: {body_ab}");
    let child_b = body_ab["remote_child_thread_id"]
        .as_str()
        .expect("remote_child_thread_id B")
        .to_string();

    wait_until(Duration::from_secs(8), || {
        let watches = host_a
            .handle
            .control()
            .list_watches(WatchListFilter {
                target_thread_id: Some(child_b.clone()),
                notify_thread_id: Some(parent_a.clone()),
                include_terminal: true,
                ..Default::default()
            })
            .unwrap_or_default();
        watches.iter().any(|w| w.state == WatchState::Delivered)
    });

    // 2. B -> A reverse delegation with Watch callback over real TLS WSS Relay.
    let (ok, status, body_ba) = invoke_session_tool(
        &host_b.handle,
        &parent_b,
        SessionControlCommand::DelegateStart,
        json!({
            "request_id": "req-nat-ba-001",
            "target_host_id": host_a.host_id,
            "workspace_id": "sws-nat-a",
            "harness": "codex",
            "prompt": "Run symmetric NAT reverse task on A",
            "watch": true,
            "watch_timeout_ms": 15000
        }),
    );
    assert!(ok && status == 200, "B->A NAT delegation failed: {body_ba}");
    let child_a = body_ba["remote_child_thread_id"]
        .as_str()
        .expect("remote_child_thread_id A")
        .to_string();

    wait_until(Duration::from_secs(8), || {
        let watches = host_b
            .handle
            .control()
            .list_watches(WatchListFilter {
                target_thread_id: Some(child_a.clone()),
                notify_thread_id: Some(parent_b.clone()),
                include_terminal: true,
                ..Default::default()
            })
            .unwrap_or_default();
        watches.iter().any(|w| w.state == WatchState::Delivered)
    });

    // 3. Cross-host `thread read` (`result` & `messages`) in both directions over Relay.
    let (ok, status, res_ab) = invoke_session_tool(
        &host_a.handle,
        &parent_a,
        SessionControlCommand::ThreadRead,
        json!({
            "host_id": host_b.host_id,
            "thread_id": child_b,
            "view": "result"
        }),
    );
    assert!(ok && status == 200, "A->B thread read result failed: {res_ab}");
    assert!(
        res_ab["result"]["content"]
            .as_str()
            .is_some_and(|c| c.contains("NAT_REPLY_B")),
        "expected NAT_REPLY_B in result view: {res_ab}"
    );

    let (ok, status, msgs_ba) = invoke_session_tool(
        &host_b.handle,
        &parent_b,
        SessionControlCommand::ThreadRead,
        json!({
            "host_id": host_a.host_id,
            "thread_id": child_a,
            "view": "messages",
            "limit": 10
        }),
    );
    assert!(ok && status == 200, "B->A thread read messages failed: {msgs_ba}");
    assert!(
        msgs_ba.to_string().contains("NAT_REPLY_A"),
        "expected NAT_REPLY_A in messages view: {msgs_ba}"
    );

    // 4. Cross-host drag-drop reference `thread://<host>/<id>`:
    //    - Open remote thread B over Relay live stream;
    //    - Send prompt from A to B carrying a local ThreadReference (normalized to thread://<host_a>/<id>);
    //    - Extract bounded excerpt of B's child thread from A over Relay.
    host_a
        .handle
        .try_send(UiCommand::OpenRemoteThread {
            host_id: host_b.host_id.clone(),
            thread_id: child_b.clone(),
            shared_workspace_id: Some("sws-nat-b".into()),
            tail_limit: 50,
            stream_queue_capacity: None,
        })
        .unwrap();
    let _opened = recv_matching(&host_a.handle, Duration::from_secs(6), |ev| match ev {
        CoreEvent::RemoteThreadOpened {
            host_id, thread, ..
        } if host_id == host_b.host_id && thread.thread_id == child_b => Some(thread),
        _ => None,
    });

    let b_turns_before_send = host_b.exec_count.load(Ordering::SeqCst);
    let local_ref = ThreadReference::local(
        parent_a.clone(),
        "NAT Parent A",
        HarnessKind::Codex,
    );
    host_a
        .handle
        .try_send(UiCommand::SendRemoteThreadPrompt {
            host_id: host_b.host_id.clone(),
            thread_id: child_b.clone(),
            shared_workspace_id: Some("sws-nat-b".into()),
            content: "Cross-host drag follow-up via relay".into(),
            references: vec![local_ref],
            draft_key: format!("remote:{}:{}", host_b.host_id, child_b),
            draft_version: 1,
        })
        .unwrap();
    recv_matching(&host_a.handle, Duration::from_secs(6), |ev| match ev {
        CoreEvent::RemotePromptSubmitted {
            host_id, thread_id, ..
        } if host_id == host_b.host_id && thread_id == child_b => Some(()),
        _ => None,
    });
    wait_until(Duration::from_secs(6), || {
        host_b.exec_count.load(Ordering::SeqCst) > b_turns_before_send
    });
    let expected_uri = format!("thread://{}/{}", host_a.host_id, parent_a);
    assert!(
        host_b
            .prompts
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains(&expected_uri)),
        "expected Host B to receive normalized cross-host drag URI {expected_uri}"
    );

    let remote_ref_b = ThreadReference::remote(
        host_b.host_id.clone(),
        child_b.clone(),
        "Remote Child B",
        HarnessKind::Codex,
    );
    host_a
        .handle
        .try_send(UiCommand::ExtractThreadReferenceExcerpt {
            target_draft_key: parent_a.clone(),
            reference: remote_ref_b,
            max_bytes: 512,
        })
        .unwrap();
    let excerpt = recv_matching(&host_a.handle, Duration::from_secs(6), |ev| match ev {
        CoreEvent::ThreadReferenceExcerptReady(ex) if ex.thread_id == child_b => Some(ex),
        _ => None,
    });
    assert!(
        excerpt.available && excerpt.excerpt.contains("NAT_REPLY_B"),
        "expected cross-host relay excerpt to be available with NAT_REPLY_B: {excerpt:?}"
    );

    host_a.handle.try_send(UiCommand::CloseRemoteThread).unwrap();

    // 5. Disconnect reconciliation anti-rerun over Relay:
    //    Seed 2 `Dispatching` delegations on Host A's DB:
    //    - `req-nat-ab-001` (already executed on Host B -> must adopt Succeeded without re-running);
    //    - `req-nat-never-arrived` (Host B has no record -> must mark UnknownDispatch, zero rerun).
    let b_exec_before_reconcile = host_b.exec_count.load(Ordering::SeqCst);
    {
        let mut db_a = WorkbenchDb::open(&host_a.db_path).expect("open Host A DB");
        let now = unix_epoch_ms();
        let hash_existing = canonical_remote_delegate_payload_hash(
            "sws-nat-b",
            HarnessKind::Codex,
            "Run symmetric NAT task on B",
        );
        let reg_existing = register_delegation(
            &mut db_a,
            &RegisterDelegationRequest {
                caller_principal: format!("peer:{}", host_a.host_id),
                request_id: "req-nat-ab-001".into(),
                payload_hash: hash_existing,
                parent_thread_id: Some(parent_a.clone()),
                target_host_id: Some(host_b.host_id.clone()),
                workspace_id: "sws-nat-b".into(),
                harness: HarnessKind::Codex,
                worktree_branch: None,
                worktree_base_ref: None,
            },
            now,
        )
        .expect("register existing dispatch seed");
        let _ = mark_dispatching(&mut db_a, &reg_existing.record().id, None, now + 1);

        let reg_missing = register_delegation(
            &mut db_a,
            &RegisterDelegationRequest {
                caller_principal: format!("peer:{}", host_a.host_id),
                request_id: "req-nat-never-arrived".into(),
                payload_hash: "deadbeef0123456789".into(),
                parent_thread_id: Some(parent_a.clone()),
                target_host_id: Some(host_b.host_id.clone()),
                workspace_id: "sws-nat-b".into(),
                harness: HarnessKind::Codex,
                worktree_branch: None,
                worktree_base_ref: None,
            },
            now + 2,
        )
        .expect("register missing dispatch seed");
        let _ = mark_dispatching(&mut db_a, &reg_missing.record().id, None, now + 3);
    }

    host_a
        .handle
        .try_send(UiCommand::ReconcileRemoteDelegations {
            host_id: host_b.host_id.clone(),
        })
        .unwrap();
    let reconciled = recv_matching(&host_a.handle, Duration::from_secs(6), |ev| match ev {
        CoreEvent::RemoteDelegationsReconciled { host_id, updated }
            if host_id == host_b.host_id =>
        {
            Some(updated)
        }
        _ => None,
    });
    assert_eq!(reconciled.len(), 2, "expected 2 reconciled records: {reconciled:?}");
    let adopted = reconciled
        .iter()
        .find(|r| r.request_id == "req-nat-ab-001")
        .expect("adopted record");
    assert_eq!(adopted.phase, DelegationPhase::Succeeded);
    let unknown = reconciled
        .iter()
        .find(|r| r.request_id == "req-nat-never-arrived")
        .expect("unknown record");
    assert_eq!(unknown.phase, DelegationPhase::UnknownDispatch);
    assert_eq!(
        host_b.exec_count.load(Ordering::SeqCst),
        b_exec_before_reconcile,
        "reconcile MUST NOT auto-rerun Host B"
    );

    // 6. Both peers MUST report active transport == PeerTransportKind::Relay.
    assert_eq!(
        host_a.handle.peer_active_transport(&host_b.host_id),
        Some(PeerTransportKind::Relay)
    );
    assert_eq!(
        host_b.handle.peer_active_transport(&host_a.host_id),
        Some(PeerTransportKind::Relay)
    );
    assert!(
        relay.metrics_snapshot().bytes_forwarded > 0,
        "real workbench-relay must have forwarded inner mTLS bytes"
    );

    // 7. Automatic direct-to-Relay fallback:
    //    Host C has direct enabled (`disable_direct = false`) and pairs with Host B using an
    //    UNREACHABLE dead direct TCP endpoint + valid `relay_url`; RPC must automatically fall back
    //    to Relay and report `PeerTransportKind::Relay`.
    let dead_port = {
        let sock = std::net::TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .expect("reserve dead port");
        sock.local_addr().unwrap().port()
    };
    let host_c = spawn_relay_only_host(
        "fallback-c",
        "FALLBACK_C",
        "sws-fb-c",
        &relay_url,
        relay_tls,
        false, // direct enabled -> tries dead endpoint first, then falls back to Relay!
        Duration::from_millis(10),
    );
    // Pair C <-> B where B's pairing code advertises the dead direct endpoint + real relay_url.
    host_c
        .handle
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Host C".into(),
            endpoints: Vec::new(),
            relay_url: None,
            ttl_ms: Some(120_000),
        })
        .unwrap();
    let code_c = recv_matching(&host_c.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PairingCodeGenerated(i) => Some(i.code),
        _ => None,
    });
    host_b
        .handle
        .try_send(UiCommand::ConsumePairingCode { code: code_c })
        .unwrap();
    let _ = recv_matching(&host_b.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerPaired { peer, .. } if peer.host_id == host_c.host_id => Some(peer),
        _ => None,
    });

    host_b
        .handle
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Host B with dead direct".into(),
            endpoints: vec![format!("127.0.0.1:{dead_port}")],
            relay_url: Some(relay_url.clone()),
            ttl_ms: Some(120_000),
        })
        .unwrap();
    let code_b_dead = recv_matching(&host_b.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PairingCodeGenerated(i) => Some(i.code),
        _ => None,
    });
    host_c
        .handle
        .try_send(UiCommand::ConsumePairingCode { code: code_b_dead })
        .unwrap();
    let _ = recv_matching(&host_c.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerPaired { peer, .. } if peer.host_id == host_b.host_id => Some(peer),
        _ => None,
    });
    grant_full_relay_test_access(&host_b.handle, &host_c.host_id, &[host_b.shared_ws_id.as_str()]);

    host_c
        .handle
        .try_send(UiCommand::LoadRemoteHostThreads {
            host_id: host_b.host_id.clone(),
            shared_workspace_id: Some("sws-nat-b".into()),
            search: None,
            cursor: None,
            limit: 20,
        })
        .unwrap();
    let fb_page = recv_matching(&host_c.handle, Duration::from_secs(8), |ev| match ev {
        CoreEvent::RemoteHostThreadsLoaded(p) if p.host_id == host_b.host_id => Some(p),
        _ => None,
    });
    assert!(
        fb_page.threads.iter().any(|t| t.thread_id == child_b),
        "fallback via Relay must return Host B's shared threads"
    );
    wait_until(Duration::from_secs(3), || {
        host_c.handle.peer_active_transport(&host_b.host_id) == Some(PeerTransportKind::Relay)
    });

    host_c.handle.shutdown();
    host_a.handle.shutdown();
    host_b.handle.shutdown();
    rt.block_on(relay.shutdown());
}
