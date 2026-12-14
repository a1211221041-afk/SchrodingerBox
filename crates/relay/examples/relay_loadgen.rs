use std::fs;
use std::io::BufReader;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use rcgen::{CertificateParams, KeyPair, PKCS_ED25519};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use rustls_pki_types::{CertificateDer, ServerName};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::client_async;
use tokio_tungstenite::tungstenite::Message;
use workbench_relay::{
    ControlClientMessage, ControlServerMessage, TunnelControlMessage,
    build_client_config_with_root_cert, derive_host_id, sign_register_challenge,
};

struct LoadArgs {
    gen_cert_dir: Option<PathBuf>,
    addr: Option<SocketAddr>,
    relay_host: String,
    cert_pem: Option<PathBuf>,
    slots: usize,
    tunnels_per_slot: usize,
    duration_secs: u64,
    frame_bytes: usize,
}

impl Default for LoadArgs {
    fn default() -> Self {
        Self {
            gen_cert_dir: None,
            addr: None,
            relay_host: "relay.bench.local".to_string(),
            cert_pem: None,
            slots: 16,
            tunnels_per_slot: 2,
            duration_secs: 6,
            frame_bytes: 16 * 1024,
        }
    }
}

fn parse_args() -> Result<LoadArgs, String> {
    let mut args = LoadArgs::default();
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut next = || it.next().ok_or_else(|| format!("missing value for {flag}"));
        match flag.as_str() {
            "--gen-cert-dir" => args.gen_cert_dir = Some(PathBuf::from(next()?)),
            "--addr" => {
                args.addr = Some(
                    next()?
                        .parse()
                        .map_err(|e| format!("invalid --addr: {e}"))?,
                )
            }
            "--relay-host" => args.relay_host = next()?,
            "--cert-pem" => args.cert_pem = Some(PathBuf::from(next()?)),
            "--slots" => {
                args.slots = next()?
                    .parse()
                    .map_err(|e| format!("invalid --slots: {e}"))?
            }
            "--tunnels-per-slot" => {
                args.tunnels_per_slot = next()?
                    .parse()
                    .map_err(|e| format!("invalid --tunnels-per-slot: {e}"))?
            }
            "--duration-secs" => {
                args.duration_secs = next()?
                    .parse()
                    .map_err(|e| format!("invalid --duration-secs: {e}"))?
            }
            "--frame-bytes" => {
                args.frame_bytes = next()?
                    .parse()
                    .map_err(|e| format!("invalid --frame-bytes: {e}"))?
            }
            other => return Err(format!("unknown arg: {other}")),
        }
    }
    Ok(args)
}

async fn connect_wss(
    addr: SocketAddr,
    relay_host: &str,
    path_and_query: &str,
    tls: Arc<rustls::ClientConfig>,
) -> Result<tokio_tungstenite::WebSocketStream<tokio_rustls::client::TlsStream<TcpStream>>, String> {
    let tcp = TcpStream::connect(addr)
        .await
        .map_err(|e| format!("tcp connect {addr}: {e}"))?;
    let _ = tcp.set_nodelay(true);
    let connector = TlsConnector::from(tls);
    let server_name =
        ServerName::try_from(relay_host.to_string()).map_err(|e| format!("server name: {e}"))?;
    let tls_stream = connector
        .connect(server_name, tcp)
        .await
        .map_err(|e| format!("tls connect: {e}"))?;
    let url = format!("wss://{relay_host}{path_and_query}");
    let (ws, _) = client_async(url, tls_stream)
        .await
        .map_err(|e| format!("wss handshake {path_and_query}: {e}"))?;
    Ok(ws)
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(2);
        }
    };

    if let Some(cert_dir) = args.gen_cert_dir {
        if let Err(err) = fs::create_dir_all(&cert_dir) {
            eprintln!("error: create cert dir: {err}");
            return ExitCode::FAILURE;
        }
        let kp = KeyPair::generate_for(&PKCS_ED25519).expect("generate tls key");
        let params = CertificateParams::new(vec![args.relay_host.clone()]).expect("cert params");
        let cert = params.self_signed(&kp).expect("self-signed cert");
        fs::write(cert_dir.join("relay_cert.pem"), cert.pem()).expect("write cert pem");
        fs::write(cert_dir.join("relay_key.pem"), kp.serialize_pem()).expect("write key pem");
        return ExitCode::SUCCESS;
    }

    let addr = match args.addr {
        Some(a) => a,
        None => {
            eprintln!("error: --addr is required");
            return ExitCode::from(2);
        }
    };
    let cert_path = match args.cert_pem {
        Some(p) => p,
        None => {
            eprintln!("error: --cert-pem is required");
            return ExitCode::from(2);
        }
    };

    let cert_bytes = fs::read(&cert_path).expect("read cert pem");
    let mut reader = BufReader::new(cert_bytes.as_slice());
    let cert_der: CertificateDer<'static> = rustls_pemfile::certs(&mut reader)
        .next()
        .expect("cert block")
        .expect("valid cert der");
    let client_tls = build_client_config_with_root_cert(cert_der).expect("client tls config");

    let rng = SystemRandom::new();
    let mut host_ids = Vec::with_capacity(args.slots);
    let mut host_tasks = Vec::with_capacity(args.slots);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);

    // 1. Register N concurrent host slots and spawn their incoming-tunnel echo handlers.
    for _ in 0..args.slots {
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("pkcs8");
        let kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("kp");
        let host_id = derive_host_id(kp.public_key().as_ref()).expect("host_id");

        let mut ctrl = connect_wss(addr, &args.relay_host, "/register", Arc::clone(&client_tls))
            .await
            .expect("connect register");
        let challenge_b64 = match ctrl.next().await.unwrap().unwrap() {
            Message::Text(t) => match serde_json::from_str::<ControlServerMessage>(t.as_str()).unwrap() {
                ControlServerMessage::RegisterChallenge { challenge_b64, .. } => challenge_b64,
                other => panic!("unexpected challenge frame: {other:?}"),
            },
            other => panic!("unexpected frame: {other:?}"),
        };
        let proof = sign_register_challenge(&kp, &args.relay_host, &host_id, &challenge_b64).unwrap();
        ctrl.send(Message::Text(
            serde_json::to_string(&ControlClientMessage::RegisterProof(proof))
                .unwrap()
                .into(),
        ))
        .await
        .unwrap();
        match ctrl.next().await.unwrap().unwrap() {
            Message::Text(t) => match serde_json::from_str::<ControlServerMessage>(t.as_str()).unwrap() {
                ControlServerMessage::RegisterAck { .. } => {}
                other => panic!("unexpected ack: {other:?}"),
            },
            other => panic!("unexpected ack frame: {other:?}"),
        }

        host_ids.push(host_id);
        let tls_clone = Arc::clone(&client_tls);
        let relay_host = args.relay_host.clone();
        let mut rx_stop = stop_rx.clone();
        host_tasks.push(tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = rx_stop.changed() => break,
                    msg = ctrl.next() => {
                        match msg {
                            Some(Ok(Message::Text(t))) => {
                                if let Ok(ControlServerMessage::IncomingTunnel { tunnel_id, tunnel_token, .. }) =
                                    serde_json::from_str::<ControlServerMessage>(t.as_str())
                                {
                                    let tls_t = Arc::clone(&tls_clone);
                                    let rh = relay_host.clone();
                                    let mut t_stop = rx_stop.clone();
                                    tokio::spawn(async move {
                                        let Ok(mut ws) = connect_wss(
                                            addr,
                                            &rh,
                                            &format!("/tunnel/{tunnel_id}?token={tunnel_token}"),
                                            tls_t,
                                        ).await else {
                                            return;
                                        };
                                        // Consume Ready control frame.
                                        let _ = ws.next().await;
                                        loop {
                                            tokio::select! {
                                                _ = t_stop.changed() => break,
                                                item = ws.next() => {
                                                    match item {
                                                        Some(Ok(Message::Binary(b))) => {
                                                            if ws.send(Message::Binary(b)).await.is_err() {
                                                                break;
                                                            }
                                                        }
                                                        Some(Ok(Message::Ping(p))) => {
                                                            let _ = ws.send(Message::Pong(p)).await;
                                                        }
                                                        _ => break,
                                                    }
                                                }
                                            }
                                        }
                                        let _ = ws.close(None).await;
                                    });
                                }
                            }
                            Some(Ok(Message::Ping(p))) => {
                                let _ = ctrl.send(Message::Pong(p)).await;
                            }
                            _ => break,
                        }
                    }
                }
            }
            let _ = ctrl.close(None).await;
        }));
    }

    // 2. Open `slots * tunnels_per_slot` concurrent bidirectional WSS tunnels and pump binary frames.
    let total_tunnels = args.slots * args.tunnels_per_slot;
    let total_roundtrip_bytes = Arc::new(AtomicU64::new(0));
    let total_frames = Arc::new(AtomicU64::new(0));
    let started = Instant::now();
    let deadline = started + Duration::from_secs(args.duration_secs);
    let mut dialer_tasks = Vec::with_capacity(total_tunnels);

    for (slot_idx, host_id) in host_ids.iter().enumerate() {
        for tunnel_idx in 0..args.tunnels_per_slot {
            let hid = host_id.clone();
            let tls_clone = Arc::clone(&client_tls);
            let relay_host = args.relay_host.clone();
            let bytes_counter = Arc::clone(&total_roundtrip_bytes);
            let frames_counter = Arc::clone(&total_frames);
            let frame_bytes = args.frame_bytes;
            let fill = ((slot_idx * 13 + tunnel_idx * 7 + 1) & 0xff) as u8;

            dialer_tasks.push(tokio::spawn(async move {
                let mut ws = connect_wss(addr, &relay_host, &format!("/dial/{hid}"), tls_clone)
                    .await
                    .expect("dial tunnel");
                match ws.next().await.unwrap().unwrap() {
                    Message::Text(t) => {
                        let ready: TunnelControlMessage =
                            serde_json::from_str(t.as_str()).expect("ready frame");
                        assert!(matches!(ready, TunnelControlMessage::Ready { .. }));
                    }
                    other => panic!("expected Ready, got {other:?}"),
                }

                let payload = vec![fill; frame_bytes];
                while Instant::now() < deadline {
                    ws.send(Message::Binary(payload.clone().into()))
                        .await
                        .expect("send binary");
                    match ws.next().await.unwrap().unwrap() {
                        Message::Binary(echoed) => {
                            assert_eq!(echoed.len(), frame_bytes);
                            assert_eq!(echoed[0], fill);
                            bytes_counter.fetch_add((frame_bytes * 2) as u64, Ordering::Relaxed);
                            frames_counter.fetch_add(1, Ordering::Relaxed);
                        }
                        other => panic!("unexpected echo frame: {other:?}"),
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                let _ = ws.close(None).await;
            }));
        }
    }

    for t in dialer_tasks {
        t.await.expect("dialer task failed");
    }

    let _ = stop_tx.send(true);
    for h in host_tasks {
        let _ = h.await;
    }

    let elapsed_ms = started.elapsed().as_millis();
    let forwarded = total_roundtrip_bytes.load(Ordering::Relaxed);
    let frames = total_frames.load(Ordering::Relaxed);
    println!(
        "{{\"slots\":{},\"tunnels\":{},\"total_wss_connections\":{},\"frames_roundtripped\":{},\"bytes_forwarded\":{},\"elapsed_ms\":{}}}",
        args.slots,
        total_tunnels,
        args.slots + total_tunnels * 2,
        frames,
        forwarded,
        elapsed_ms
    );
    ExitCode::SUCCESS
}
