use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use rcgen::{CertificateParams, KeyPair, PKCS_ED25519};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use rustls_pki_types::{CertificateDer, ServerName};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, client_async};
use workbench_relay::{
    ControlClientMessage, ControlServerMessage, RelayConfig, RelayHandle, RelayServer,
    RelayTlsMode, TunnelControlMessage, build_client_config_with_root_cert, close_codes,
    decode_b64_exact, derive_host_id, encode_b64, load_server_config_from_pem_bytes,
    sign_register_challenge,
};

type ClientWs = WebSocketStream<MaybeTlsStream<TcpStream>>;
type TlsClientWs = WebSocketStream<tokio_rustls::client::TlsStream<TcpStream>>;

fn gen_host_keypair() -> (Ed25519KeyPair, String) {
    let rng = SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("generate ed25519 pkcs8");
    let kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("parse ed25519 pkcs8");
    let host_id = derive_host_id(kp.public_key().as_ref()).expect("derive host_id");
    (kp, host_id)
}

async fn connect_ws(addr: SocketAddr, path_and_query: &str) -> ClientWs {
    let tcp = TcpStream::connect(addr).await.expect("connect tcp");
    let url = format!("ws://{addr}{path_and_query}");
    let (ws, _resp) = client_async(url, MaybeTlsStream::Plain(tcp))
        .await
        .expect("ws handshake");
    ws
}

async fn connect_wss(
    addr: SocketAddr,
    relay_host: &str,
    path_and_query: &str,
    client_tls: Arc<rustls::ClientConfig>,
) -> TlsClientWs {
    let tcp = TcpStream::connect(addr).await.expect("connect tcp");
    let connector = TlsConnector::from(client_tls);
    let server_name = ServerName::try_from(relay_host.to_string()).expect("valid server name");
    let tls = connector
        .connect(server_name, tcp)
        .await
        .expect("tls connect");
    let url = format!("wss://{relay_host}{path_and_query}");
    let (ws, _resp) = client_async(url, tls).await.expect("wss handshake");
    ws
}

async fn register_plain_host(
    addr: SocketAddr,
    relay_host: &str,
    kp: &Ed25519KeyPair,
    host_id: &str,
) -> (ClientWs, String) {
    let mut ws = connect_ws(addr, "/register").await;
    let first = recv_text_json::<ControlServerMessage>(&mut ws).await;
    let challenge_b64 = match first {
        ControlServerMessage::RegisterChallenge {
            relay_host: srv_host,
            challenge_b64,
            ..
        } => {
            assert_eq!(srv_host, relay_host);
            challenge_b64
        }
        other => panic!("expected RegisterChallenge, got {other:?}"),
    };
    let proof = sign_register_challenge(kp, relay_host, host_id, &challenge_b64).unwrap();
    let payload = serde_json::to_string(&ControlClientMessage::RegisterProof(proof)).unwrap();
    ws.send(Message::Text(payload.into())).await.unwrap();

    match recv_text_json::<ControlServerMessage>(&mut ws).await {
        ControlServerMessage::RegisterAck {
            host_id: ack_id, ..
        } => {
            assert_eq!(ack_id, host_id);
        }
        other => panic!("expected RegisterAck, got {other:?}"),
    }
    (ws, challenge_b64)
}

async fn recv_text_json<T: serde::de::DeserializeOwned>(ws: &mut ClientWs) -> T {
    let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out waiting for text frame")
        .expect("stream ended unexpectedly")
        .expect("ws read error");
    match msg {
        Message::Text(txt) => serde_json::from_str(txt.as_str()).expect("valid json frame"),
        other => panic!("expected Text frame, got {other:?}"),
    }
}

async fn expect_close_code(ws: &mut ClientWs, expected: u16) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_secs(2), ws.next()).await {
            Ok(Some(Ok(Message::Close(Some(CloseFrame { code, .. }))))) => {
                assert_eq!(u16::from(code), expected, "unexpected WS close code");
                return;
            }
            Ok(Some(Ok(Message::Text(_)))) => {
                // Skip optional structured Error frame sent right before Close.
                continue;
            }
            Ok(Some(Ok(Message::Ping(p)))) => {
                let _ = ws.send(Message::Pong(p)).await;
            }
            Ok(None) => panic!("stream closed without CloseFrame(code={expected})"),
            Ok(Some(Err(err))) => panic!("ws error waiting for CloseFrame({expected}): {err}"),
            Ok(Some(Ok(other))) => panic!("unexpected frame while waiting for close: {other:?}"),
            Err(_) => continue,
        }
    }
    panic!("timed out waiting for close code {expected}");
}

async fn wait_for_metrics<F>(handle: &RelayHandle, mut predicate: F)
where
    F: FnMut(workbench_relay::RelayMetricsSnapshot) -> bool,
{
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let snap = handle.metrics_snapshot();
        if predicate(snap) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("metrics predicate not met; final snapshot: {:?}", handle.metrics_snapshot());
}

fn plain_test_config(relay_host: &str) -> RelayConfig {
    let mut cfg = RelayConfig::new(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        relay_host,
        RelayTlsMode::PlaintextForTest,
    );
    cfg.rate_limit_bytes_per_sec = 0; // unlimited unless a test specifically checks throttling
    cfg
}

#[tokio::test]
async fn wss_tls_registration_and_opaque_bidirectional_transfer_over_1_mib() {
    let relay_host = "relay.workbench.test";
    let key_pair = KeyPair::generate_for(&PKCS_ED25519).expect("generate tls key");
    let params = CertificateParams::new(vec![relay_host.to_string()]).expect("cert params");
    let cert = params.self_signed(&key_pair).expect("self-signed cert");
    let cert_pem = cert.pem();
    let key_pem = key_pair.serialize_pem();
    let cert_der = CertificateDer::from(cert.der().as_ref().to_vec());

    let server_tls =
        load_server_config_from_pem_bytes(cert_pem.as_bytes(), key_pem.as_bytes()).unwrap();
    let client_tls = build_client_config_with_root_cert(cert_der).unwrap();

    let mut cfg = RelayConfig::new(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        relay_host,
        RelayTlsMode::Rustls(server_tls),
    );
    cfg.rate_limit_bytes_per_sec = 0;
    let handle = RelayServer::spawn(cfg).await.expect("spawn wss relay");
    let addr = handle.local_addr();

    let (host_kp, host_id) = gen_host_keypair();
    let mut host_ctrl = connect_wss(addr, relay_host, "/register", Arc::clone(&client_tls)).await;
    let challenge = match host_ctrl.next().await.unwrap().unwrap() {
        Message::Text(txt) => serde_json::from_str::<ControlServerMessage>(txt.as_str()).unwrap(),
        other => panic!("expected challenge, got {other:?}"),
    };
    let challenge_b64 = match challenge {
        ControlServerMessage::RegisterChallenge { challenge_b64, .. } => challenge_b64,
        other => panic!("unexpected: {other:?}"),
    };
    let proof = sign_register_challenge(&host_kp, relay_host, &host_id, &challenge_b64).unwrap();
    host_ctrl
        .send(Message::Text(
            serde_json::to_string(&ControlClientMessage::RegisterProof(proof))
                .unwrap()
                .into(),
        ))
        .await
        .unwrap();
    let ack = match host_ctrl.next().await.unwrap().unwrap() {
        Message::Text(txt) => serde_json::from_str::<ControlServerMessage>(txt.as_str()).unwrap(),
        other => panic!("expected ack, got {other:?}"),
    };
    assert!(matches!(ack, ControlServerMessage::RegisterAck { .. }));

    // Dial via WSS.
    let mut dialer_ws = connect_wss(
        addr,
        relay_host,
        &format!("/dial/{host_id}"),
        Arc::clone(&client_tls),
    )
    .await;

    let incoming = match host_ctrl.next().await.unwrap().unwrap() {
        Message::Text(txt) => serde_json::from_str::<ControlServerMessage>(txt.as_str()).unwrap(),
        other => panic!("expected incoming tunnel, got {other:?}"),
    };
    let (tunnel_id, tunnel_token) = match incoming {
        ControlServerMessage::IncomingTunnel {
            tunnel_id,
            tunnel_token,
            ..
        } => (tunnel_id, tunnel_token),
        other => panic!("unexpected: {other:?}"),
    };

    let mut host_data = connect_wss(
        addr,
        relay_host,
        &format!("/tunnel/{tunnel_id}?token={tunnel_token}"),
        Arc::clone(&client_tls),
    )
    .await;

    // Both receive Ready control frame before opaque binary phase.
    for ws in [&mut dialer_ws, &mut host_data] {
        let ready = match ws.next().await.unwrap().unwrap() {
            Message::Text(txt) => {
                serde_json::from_str::<TunnelControlMessage>(txt.as_str()).unwrap()
            }
            other => panic!("expected Ready, got {other:?}"),
        };
        assert_eq!(ready, TunnelControlMessage::Ready { tunnel_id: tunnel_id.clone() });
    }

    // Bidirectional 1.5 MiB opaque non-UTF-8 binary stream (24 x 64 KiB chunks each direction).
    let chunk_size = 64 * 1024;
    let num_chunks = 24usize;
    let total_bytes = chunk_size * num_chunks;
    let dialer_payload: Vec<u8> = (0..total_bytes)
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 8)) & 0xff) as u8)
        .collect();
    let host_payload: Vec<u8> = (0..total_bytes)
        .map(|i| ((i.wrapping_mul(17).wrapping_add(0xa5)) & 0xff) as u8)
        .collect();

    let d_expected = dialer_payload.clone();
    let h_expected = host_payload.clone();

    let (mut d_sink, mut d_stream) = dialer_ws.split();
    let (mut h_sink, mut h_stream) = host_data.split();

    let d_send = tokio::spawn(async move {
        for chunk in dialer_payload.chunks(chunk_size) {
            d_sink.send(Message::Binary(chunk.to_vec().into())).await.unwrap();
        }
        d_sink
    });
    let h_send = tokio::spawn(async move {
        for chunk in host_payload.chunks(chunk_size) {
            h_sink.send(Message::Binary(chunk.to_vec().into())).await.unwrap();
        }
        h_sink
    });
    let h_recv = tokio::spawn(async move {
        let mut received = Vec::with_capacity(total_bytes);
        while received.len() < total_bytes {
            match h_stream.next().await.unwrap().unwrap() {
                Message::Binary(b) => received.extend_from_slice(&b),
                other => panic!("unexpected host frame: {other:?}"),
            }
        }
        received
    });
    let d_recv = tokio::spawn(async move {
        let mut received = Vec::with_capacity(total_bytes);
        while received.len() < total_bytes {
            match d_stream.next().await.unwrap().unwrap() {
                Message::Binary(b) => received.extend_from_slice(&b),
                other => panic!("unexpected dialer frame: {other:?}"),
            }
        }
        received
    });

    let (d_sink, h_sink, got_on_host, got_on_dialer) =
        tokio::join!(d_send, h_send, h_recv, d_recv);
    assert_eq!(got_on_host.unwrap(), d_expected);
    assert_eq!(got_on_dialer.unwrap(), h_expected);

    drop(d_sink);
    drop(h_sink);
    drop(host_ctrl);

    wait_for_metrics(&handle, |m| {
        m.active_connections == 0
            && m.active_slots == 0
            && m.pending_tunnels == 0
            && m.active_tunnels == 0
            && m.bytes_forwarded >= (total_bytes as u64) * 2
    })
    .await;
    handle.shutdown().await;
}

#[tokio::test]
async fn rejects_tampered_signature_wrong_host_wrong_id_replay_and_timeout() {
    let mut cfg = plain_test_config("relay.auth.local");
    cfg.register_timeout = Duration::from_millis(350);
    let handle = RelayServer::spawn(cfg).await.unwrap();
    let addr = handle.local_addr();
    let (kp, host_id) = gen_host_keypair();

    // 1) Registration timeout (silent client).
    let mut silent = connect_ws(addr, "/register").await;
    let _ = recv_text_json::<ControlServerMessage>(&mut silent).await;
    expect_close_code(&mut silent, close_codes::REGISTRATION_TIMEOUT).await;

    // 2) Tampered signature.
    let mut ws = connect_ws(addr, "/register").await;
    let c = match recv_text_json::<ControlServerMessage>(&mut ws).await {
        ControlServerMessage::RegisterChallenge { challenge_b64, .. } => challenge_b64,
        other => panic!("unexpected {other:?}"),
    };
    let mut tampered = sign_register_challenge(&kp, "relay.auth.local", &host_id, &c).unwrap();
    let mut sig = decode_b64_exact::<64>(&tampered.signature_b64, "sig").unwrap();
    sig[3] ^= 0xff;
    tampered.signature_b64 = encode_b64(&sig);
    ws.send(Message::Text(
        serde_json::to_string(&ControlClientMessage::RegisterProof(tampered))
            .unwrap()
            .into(),
    ))
    .await
    .unwrap();
    expect_close_code(&mut ws, close_codes::AUTH_FAILED).await;

    // 3) Wrong relay_host signed.
    let mut ws = connect_ws(addr, "/register").await;
    let c = match recv_text_json::<ControlServerMessage>(&mut ws).await {
        ControlServerMessage::RegisterChallenge { challenge_b64, .. } => challenge_b64,
        other => panic!("unexpected {other:?}"),
    };
    let wrong_host = sign_register_challenge(&kp, "evil.relay.local", &host_id, &c).unwrap();
    ws.send(Message::Text(
        serde_json::to_string(&ControlClientMessage::RegisterProof(wrong_host))
            .unwrap()
            .into(),
    ))
    .await
    .unwrap();
    expect_close_code(&mut ws, close_codes::AUTH_FAILED).await;

    // 4) Wrong host_id (does not match public key).
    let mut ws = connect_ws(addr, "/register").await;
    let c = match recv_text_json::<ControlServerMessage>(&mut ws).await {
        ControlServerMessage::RegisterChallenge { challenge_b64, .. } => challenge_b64,
        other => panic!("unexpected {other:?}"),
    };
    let wrong_id =
        sign_register_challenge(&kp, "relay.auth.local", "wb-1111111111111111", &c).unwrap();
    ws.send(Message::Text(
        serde_json::to_string(&ControlClientMessage::RegisterProof(wrong_id))
            .unwrap()
            .into(),
    ))
    .await
    .unwrap();
    expect_close_code(&mut ws, close_codes::AUTH_FAILED).await;

    // 5) Replaying a previously valid proof signed against an older challenge on a new connection.
    let (legit_ws, old_challenge) = register_plain_host(addr, "relay.auth.local", &kp, &host_id).await;
    let replayed_proof =
        sign_register_challenge(&kp, "relay.auth.local", &host_id, &old_challenge).unwrap();
    let mut replay_ws = connect_ws(addr, "/register").await;
    let _new_challenge = recv_text_json::<ControlServerMessage>(&mut replay_ws).await;
    replay_ws
        .send(Message::Text(
            serde_json::to_string(&ControlClientMessage::RegisterProof(replayed_proof))
                .unwrap()
                .into(),
        ))
        .await
        .unwrap();
    expect_close_code(&mut replay_ws, close_codes::AUTH_FAILED).await;

    drop(legit_ws);
    wait_for_metrics(&handle, |m| m.active_connections == 0 && m.active_slots == 0).await;
    handle.shutdown().await;
}

#[tokio::test]
async fn prevents_slot_preemption_and_preserves_live_owner_while_allowing_same_key_reconnect() {
    let handle = RelayServer::spawn(plain_test_config("relay.slot.local"))
        .await
        .unwrap();
    let addr = handle.local_addr();

    let (owner_kp, owner_id) = gen_host_keypair();
    let (attacker_kp, _attacker_id) = gen_host_keypair();

    let (mut owner_ctrl, _) =
        register_plain_host(addr, "relay.slot.local", &owner_kp, &owner_id).await;

    // Attacker with a DIFFERENT valid Ed25519 key attempts to hijack `owner_id`.
    let mut hijack_ws = connect_ws(addr, "/register").await;
    let c = match recv_text_json::<ControlServerMessage>(&mut hijack_ws).await {
        ControlServerMessage::RegisterChallenge { challenge_b64, .. } => challenge_b64,
        other => panic!("unexpected {other:?}"),
    };
    let hijack_proof =
        sign_register_challenge(&attacker_kp, "relay.slot.local", &owner_id, &c).unwrap();
    hijack_ws
        .send(Message::Text(
            serde_json::to_string(&ControlClientMessage::RegisterProof(hijack_proof))
                .unwrap()
                .into(),
        ))
        .await
        .unwrap();
    expect_close_code(&mut hijack_ws, close_codes::SLOT_OCCUPIED).await;
    assert_eq!(handle.metrics_snapshot().rejected_slot_occupied, 1);

    // Verify original owner's slot is STILL alive and serves a real dialer seamlessly!
    let mut dialer = connect_ws(addr, &format!("/dial?target={owner_id}")).await;
    let (tunnel_id, tunnel_token) = match recv_text_json::<ControlServerMessage>(&mut owner_ctrl).await {
        ControlServerMessage::IncomingTunnel {
            tunnel_id,
            tunnel_token,
            ..
        } => (tunnel_id, tunnel_token),
        other => panic!("expected IncomingTunnel on intact owner slot, got {other:?}"),
    };

    // Also verify wrong tunnel_token does NOT hijack or delete the pending tunnel.
    let mut bad_attach = connect_ws(addr, &format!("/tunnel/{tunnel_id}?token=wrongtoken")).await;
    expect_close_code(&mut bad_attach, close_codes::PROTOCOL_ERROR).await;

    // Legitimate owner attaches and exchanges binary payload.
    let mut owner_data =
        connect_ws(addr, &format!("/tunnel/{tunnel_id}?token={tunnel_token}")).await;
    let _ = recv_text_json::<TunnelControlMessage>(&mut dialer).await;
    let _ = recv_text_json::<TunnelControlMessage>(&mut owner_data).await;
    dialer.send(Message::Binary(b"still-healthy".to_vec().into())).await.unwrap();
    match owner_data.next().await.unwrap().unwrap() {
        Message::Binary(b) => assert_eq!(b.as_ref(), b"still-healthy"),
        other => panic!("expected binary payload, got {other:?}"),
    }
    drop(dialer);
    drop(owner_data);

    // Now the SAME Ed25519 owner reconnects: new session takes over and old session gets 4004.
    let (mut owner_ctrl_v2, _) =
        register_plain_host(addr, "relay.slot.local", &owner_kp, &owner_id).await;
    expect_close_code(&mut owner_ctrl, close_codes::SLOT_REPLACED).await;
    drop(owner_ctrl);

    // Ensure the slot remained registered under v2 (old drop guard did NOT delete v2!).
    assert_eq!(handle.metrics_snapshot().active_slots, 1);
    let dialer2 = connect_ws(addr, &format!("/dial/{owner_id}")).await;
    match recv_text_json::<ControlServerMessage>(&mut owner_ctrl_v2).await {
        ControlServerMessage::IncomingTunnel { .. } => {}
        other => panic!("expected IncomingTunnel on reconnected slot, got {other:?}"),
    }

    drop(dialer2);
    drop(owner_ctrl_v2);
    wait_for_metrics(&handle, |m| {
        m.active_connections == 0 && m.active_slots == 0 && m.pending_tunnels == 0
    })
    .await;
    handle.shutdown().await;
}

#[tokio::test]
async fn enforces_per_slot_and_global_connection_limits() {
    let mut cfg = plain_test_config("relay.limit.local");
    cfg.max_tunnels_per_slot = 1;
    cfg.max_global_conns = 4; // 1 host ctrl + 1 dialer + 1 host attach = 3; 4th dial hits per-slot cap
    let handle = RelayServer::spawn(cfg).await.unwrap();
    let addr = handle.local_addr();

    let (kp, host_id) = gen_host_keypair();
    let (mut ctrl, _) = register_plain_host(addr, "relay.limit.local", &kp, &host_id).await;

    // First tunnel occupies the single per-slot tunnel permit.
    let mut d1 = connect_ws(addr, &format!("/dial/{host_id}")).await;
    let (tid, tok) = match recv_text_json::<ControlServerMessage>(&mut ctrl).await {
        ControlServerMessage::IncomingTunnel {
            tunnel_id,
            tunnel_token,
            ..
        } => (tunnel_id, tunnel_token),
        other => panic!("unexpected {other:?}"),
    };
    let mut h1 = connect_ws(addr, &format!("/tunnel/{tid}?token={tok}")).await;
    let _ = recv_text_json::<TunnelControlMessage>(&mut d1).await;
    let _ = recv_text_json::<TunnelControlMessage>(&mut h1).await;

    // Second dial to same slot exceeds max_tunnels_per_slot = 1 -> 4006.
    let mut d2 = connect_ws(addr, &format!("/dial/{host_id}")).await;
    expect_close_code(&mut d2, close_codes::CAPACITY_EXCEEDED).await;

    // Register a second host to consume the 4th global connection permit, then verify 5th hits global limit.
    let (kp2, host_id2) = gen_host_keypair();
    let (ctrl2, _) = register_plain_host(addr, "relay.limit.local", &kp2, &host_id2).await;
    assert_eq!(handle.metrics_snapshot().active_connections, 4);

    let mut overflow = connect_ws(addr, "/register").await;
    expect_close_code(&mut overflow, close_codes::CAPACITY_EXCEEDED).await;

    drop(d1);
    drop(h1);
    drop(ctrl);
    drop(ctrl2);
    wait_for_metrics(&handle, |m| {
        m.active_connections == 0 && m.active_slots == 0 && m.active_tunnels == 0
    })
    .await;
    handle.shutdown().await;
}

#[tokio::test]
async fn enforces_bandwidth_rate_limit_idle_timeout_and_instant_peer_teardown() {
    let mut cfg = plain_test_config("relay.pace.local");
    cfg.rate_limit_bytes_per_sec = 200_000; // 200 KB/s
    cfg.rate_limit_burst_bytes = 32_768; // 32 KiB burst
    cfg.idle_timeout = Duration::from_millis(450);
    cfg.heartbeat_interval = Duration::from_secs(30);
    let handle = RelayServer::spawn(cfg).await.unwrap();
    let addr = handle.local_addr();

    let (kp, host_id) = gen_host_keypair();
    let (mut ctrl, _) = register_plain_host(addr, "relay.pace.local", &kp, &host_id).await;

    let mut dialer = connect_ws(addr, &format!("/dial/{host_id}")).await;
    let (tid, tok) = match recv_text_json::<ControlServerMessage>(&mut ctrl).await {
        ControlServerMessage::IncomingTunnel {
            tunnel_id,
            tunnel_token,
            ..
        } => (tunnel_id, tunnel_token),
        other => panic!("unexpected {other:?}"),
    };
    let mut host_data = connect_ws(addr, &format!("/tunnel/{tid}?token={tok}")).await;
    let _ = recv_text_json::<TunnelControlMessage>(&mut dialer).await;
    let _ = recv_text_json::<TunnelControlMessage>(&mut host_data).await;

    // 1) Bandwidth pacing: send 4 x 32 KiB = 128 KiB -> after 32 KiB burst, remaining 96 KiB @ 200 KB/s takes ~480 ms.
    let start = Instant::now();
    let frame = vec![0x5a_u8; 32 * 1024];
    for _ in 0..4 {
        dialer.send(Message::Binary(frame.clone().into())).await.unwrap();
    }
    let mut total_rx = 0usize;
    while total_rx < 128 * 1024 {
        match host_data.next().await.unwrap().unwrap() {
            Message::Binary(b) => total_rx += b.len(),
            other => panic!("expected binary frame, got {other:?}"),
        }
    }
    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_millis(350),
        "expected bandwidth throttling >= 350ms, got {elapsed:?}"
    );

    // 2) Tunnel idle timeout: stop sending binary frames and verify both sides receive 4007.
    expect_close_code(&mut dialer, close_codes::IDLE_TIMEOUT).await;
    expect_close_code(&mut host_data, close_codes::IDLE_TIMEOUT).await;
    wait_for_metrics(&handle, |m| m.active_tunnels == 0).await;

    // 3) Instant disconnect teardown & zero handle leak: open another tunnel, abruptly drop dialer.
    // Re-register first in case the control slot also idled out during the 450ms test window.
    drop(ctrl);
    wait_for_metrics(&handle, |m| m.active_slots == 0).await;

    let mut cfg2 = plain_test_config("relay.drop.local");
    cfg2.idle_timeout = Duration::from_secs(30);
    let handle2 = RelayServer::spawn(cfg2).await.unwrap();
    let addr2 = handle2.local_addr();
    let (mut ctrl2, _) = register_plain_host(addr2, "relay.drop.local", &kp, &host_id).await;
    let mut d2 = connect_ws(addr2, &format!("/dial/{host_id}")).await;
    let (tid2, tok2) = match recv_text_json::<ControlServerMessage>(&mut ctrl2).await {
        ControlServerMessage::IncomingTunnel {
            tunnel_id,
            tunnel_token,
            ..
        } => (tunnel_id, tunnel_token),
        other => panic!("unexpected {other:?}"),
    };
    let mut h2 = connect_ws(addr2, &format!("/tunnel/{tid2}?token={tok2}")).await;
    let _ = recv_text_json::<TunnelControlMessage>(&mut d2).await;
    let _ = recv_text_json::<TunnelControlMessage>(&mut h2).await;
    assert_eq!(handle2.metrics_snapshot().active_tunnels, 1);

    // Abruptly close dialer and ensure host side closes immediately with 4010 and counters drop.
    let _ = d2.close(None).await;
    drop(d2);
    expect_close_code(&mut h2, close_codes::PEER_DISCONNECTED).await;
    drop(h2);
    wait_for_metrics(&handle2, |m| m.active_tunnels == 0 && m.active_connections == 1).await;

    drop(ctrl2);
    wait_for_metrics(&handle2, |m| {
        m.active_connections == 0
            && m.active_slots == 0
            && m.pending_tunnels == 0
            && m.active_tunnels == 0
    })
    .await;
    handle.shutdown().await;
    handle2.shutdown().await;
}

#[tokio::test]
async fn handles_offline_dial_attach_timeout_multi_tunnel_isolation_oversize_and_control_idle() {
    let mut cfg = plain_test_config("relay.edge.local");
    cfg.tunnel_attach_timeout = Duration::from_millis(300);
    cfg.max_frame_bytes = 4096;
    cfg.idle_timeout = Duration::from_millis(500);
    cfg.heartbeat_interval = Duration::from_secs(30);
    let handle = RelayServer::spawn(cfg).await.unwrap();
    let addr = handle.local_addr();

    // 1) Dialing an offline slot returns 4005 SlotNotFound.
    let mut offline_dial = connect_ws(addr, "/dial/wb-deadbeefdeadbeef").await;
    expect_close_code(&mut offline_dial, close_codes::SLOT_NOT_FOUND).await;

    // 2) Host registers, ignores IncomingTunnel -> dialer times out with 4009 and pending_tunnels returns to 0.
    let (kp, host_id) = gen_host_keypair();
    let (mut ctrl, _) = register_plain_host(addr, "relay.edge.local", &kp, &host_id).await;
    let mut timed_out_dial = connect_ws(addr, &format!("/dial/{host_id}")).await;
    match recv_text_json::<ControlServerMessage>(&mut ctrl).await {
        ControlServerMessage::IncomingTunnel { .. } => {}
        other => panic!("expected IncomingTunnel, got {other:?}"),
    }
    expect_close_code(&mut timed_out_dial, close_codes::TUNNEL_TIMEOUT).await;
    wait_for_metrics(&handle, |m| m.pending_tunnels == 0).await;

    // 3) Control slot idle timeout reclaims slot cleanly when client stays unresponsive.
    expect_close_code(&mut ctrl, close_codes::IDLE_TIMEOUT).await;
    drop(ctrl);
    wait_for_metrics(&handle, |m| m.active_slots == 0 && m.active_connections == 0).await;
    handle.shutdown().await;

    // 4) Multiple concurrent tunnels on a single slot remain isolated + oversize frame rejected cleanly.
    let mut cfg2 = plain_test_config("relay.multi.local");
    cfg2.max_frame_bytes = 4096;
    let handle2 = RelayServer::spawn(cfg2).await.unwrap();
    let addr2 = handle2.local_addr();
    let (mut ctrl2, _) = register_plain_host(addr2, "relay.multi.local", &kp, &host_id).await;

    let mut pairs = Vec::new();
    for idx in 0..4usize {
        let mut dialer = connect_ws(addr2, &format!("/dial/{host_id}")).await;
        let (tid, tok) = match recv_text_json::<ControlServerMessage>(&mut ctrl2).await {
            ControlServerMessage::IncomingTunnel {
                tunnel_id,
                tunnel_token,
                ..
            } => (tunnel_id, tunnel_token),
            other => panic!("unexpected {other:?}"),
        };
        let mut host_data = connect_ws(addr2, &format!("/tunnel/{tid}?token={tok}")).await;
        let _ = recv_text_json::<TunnelControlMessage>(&mut dialer).await;
        let _ = recv_text_json::<TunnelControlMessage>(&mut host_data).await;
        pairs.push((idx, dialer, host_data));
    }
    assert_eq!(handle2.metrics_snapshot().active_tunnels, 4);

    for (idx, dialer, host_data) in &mut pairs {
        let tag = format!("tunnel-{idx}-opaque-payload").into_bytes();
        dialer.send(Message::Binary(tag.clone().into())).await.unwrap();
        match host_data.next().await.unwrap().unwrap() {
            Message::Binary(b) => assert_eq!(b.as_ref(), tag.as_slice()),
            other => panic!("expected binary on tunnel {idx}, got {other:?}"),
        }
    }

    // Send an oversize frame (> 4096 bytes) on tunnel 0; relay rejects it cleanly without leaking.
    let (_, mut d0, mut h0) = pairs.remove(0);
    let _ = d0.send(Message::Binary(vec![0xAB; 8192].into())).await;
    // Peer side must be closed promptly (either protocol error or peer disconnected).
    let closed_frame = tokio::time::timeout(Duration::from_secs(3), h0.next()).await;
    assert!(closed_frame.is_ok(), "oversize frame should close peer tunnel promptly");
    drop(d0);
    drop(h0);
    drop(pairs);
    drop(ctrl2);

    wait_for_metrics(&handle2, |m| {
        m.active_connections == 0
            && m.active_slots == 0
            && m.pending_tunnels == 0
            && m.active_tunnels == 0
    })
    .await;
    handle2.shutdown().await;
}
