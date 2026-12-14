//! End-to-end security & protocol verification for M6-01, M6-02, and M6-03:
//! - Persistent Ed25519 host identity + one-time pairing codes + SQLite v7 CoreRuntime commands
//! - Reusable `rustls` TLS 1.3 mTLS over both loopback TCP (M6) and generic `tokio::io::duplex`
//!   byte streams (M7 relay tunnel reuse), with live DB-synced revocation and no resumption/0-RTT
//! - End-to-end remote JSON policy gate over mTLS verifying zero local process dispatches on all
//!   unauthorized workspace, path traversal, executable, `env`, and approval/sandbox escalation inputs.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use workbench_core::command::{CoreEvent, CoreRuntime, CoreRuntimeConfig, UiCommand};
use workbench_core::peer::{
    AuthorizedRemoteAction, HostIdentity, LivePeerTrustStore, PairingNonceRegistry,
    PeerMtlsAcceptor, PeerMtlsConnector, TrustedPeer, bind_peer_tcp_listener,
    consume_peer_pairing_code_into_db, dispatch_authorized_remote_request,
    validate_peer_bind_addr,
};
use workbench_core::store::{WorkbenchDb, unix_epoch_ms};

fn temp_test_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "workbench-m6-e2e-{label}-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

fn recv_matching<F, T>(
    handle: &workbench_core::command::CoreHandle,
    timeout: Duration,
    mut predicate: F,
) -> T
where
    F: FnMut(CoreEvent) -> Option<T>,
{
    let deadline = Instant::now() + timeout;
    loop {
        let now = Instant::now();
        assert!(now < deadline, "timed out waiting for expected CoreEvent");
        let remaining = deadline - now;
        let seq = handle
            .receiver()
            .recv_timeout(remaining.min(Duration::from_millis(200)))
            .expect("receive CoreEvent");
        if let Some(found) = predicate(seq.event) {
            return found;
        }
    }
}

#[test]
fn core_runtime_persists_host_identity_pairing_revocation_and_shared_workspaces_across_restart() {
    let dir_a = temp_test_dir("host-a");
    let dir_b = temp_test_dir("host-b");
    let db_a = dir_a.join("workbench.db");
    let db_b = dir_b.join("workbench.db");

    let cfg = || CoreRuntimeConfig::default().with_control_pipe(false);

    // Boot Host A and Host B.
    let handle_a = CoreRuntime::spawn_file(db_a.clone(), cfg());
    let handle_b = CoreRuntime::spawn_file(db_b.clone(), cfg());

    handle_a
        .try_send(UiCommand::LoadInitialState { thread_page_size: 20 })
        .unwrap();
    let snap_a = recv_matching(&handle_a, Duration::from_secs(5), |ev| match ev {
        CoreEvent::InitialStateLoaded(snap) => Some(snap),
        _ => None,
    });
    let id_a = snap_a
        .local_host_identity
        .expect("Host A initial snapshot must include local_host_identity");
    assert!(id_a.host_id.starts_with("wb-"));
    assert_eq!(id_a.cert_sha256.len(), 64);

    // Host A issues a one-time pairing code.
    handle_a
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Home Desktop".into(),
            endpoints: vec!["100.64.1.10:41234".into()],
            relay_url: Some("wss://relay.example.com/v1".into()),
            ttl_ms: Some(120_000),
        })
        .unwrap();
    let issued = recv_matching(&handle_a, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PairingCodeGenerated(code) => Some(code),
        _ => None,
    });
    assert_eq!(issued.payload.host_id, id_a.host_id);
    assert_eq!(issued.payload.cert_sha256, id_a.cert_sha256);

    // Host B consumes Host A's pairing code once -> succeeds.
    handle_b
        .try_send(UiCommand::ConsumePairingCode {
            code: issued.code.clone(),
        })
        .unwrap();
    let paired = recv_matching(&handle_b, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerPaired { peer, peers } => Some((peer, peers)),
        _ => None,
    });
    assert_eq!(paired.0.host_id, id_a.host_id);
    assert_eq!(paired.0.cert_sha256, id_a.cert_sha256);
    assert_eq!(paired.1.len(), 1);

    // Replaying the exact same pairing code on Host B is rejected with CoreEvent::Error.
    handle_b
        .try_send(UiCommand::ConsumePairingCode { code: issued.code })
        .unwrap();
    let replay_err = recv_matching(&handle_b, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Error { operation, message } if operation == "ConsumePairingCode" => {
            Some(message)
        }
        _ => None,
    });
    assert!(
        replay_err.contains("already been consumed"),
        "expected replay rejection, got: {replay_err}"
    );

    // Host B opens a local project and shares it via whitelist.
    handle_b
        .try_send(UiCommand::OpenWorkspace {
            path: r"D:\WorkSpace\m6-shared-demo".into(),
        })
        .unwrap();
    let proj_b = recv_matching(&handle_b, Duration::from_secs(5), |ev| match ev {
        CoreEvent::WorkspaceOpened { project, .. } => Some(project),
        _ => None,
    });
    handle_b
        .try_send(UiCommand::SetSharedWorkspaceEnabled {
            project_id: proj_b.id.clone(),
            shared_workspace_id: Some("sws-demo-01".into()),
            enabled: true,
        })
        .unwrap();
    let sw = recv_matching(&handle_b, Duration::from_secs(5), |ev| match ev {
        CoreEvent::SharedWorkspaceUpdated { workspace, .. } => Some(workspace),
        _ => None,
    });
    assert_eq!(sw.shared_workspace_id, "sws-demo-01");
    assert!(sw.enabled);

    // Host B revokes Host A.
    handle_b
        .try_send(UiCommand::SetPairedPeerRevoked {
            host_id: id_a.host_id.clone(),
            revoked: true,
        })
        .unwrap();
    let revoked_ev = recv_matching(&handle_b, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PairedPeerRevocationUpdated {
            host_id,
            revoked,
            peers,
        } => Some((host_id, revoked, peers)),
        _ => None,
    });
    assert_eq!(revoked_ev.0, id_a.host_id);
    assert!(revoked_ev.1);
    assert!(revoked_ev.2[0].revoked);

    handle_a.shutdown_sync();
    handle_b.shutdown_sync();

    // Cold restart both hosts: Host A reloads identical Ed25519 identity; Host B reloads revoked peer + shared workspace.
    let handle_a2 = CoreRuntime::spawn_file(db_a, cfg());
    handle_a2
        .try_send(UiCommand::GetLocalHostIdentity)
        .unwrap();
    let id_a2 = recv_matching(&handle_a2, Duration::from_secs(5), |ev| match ev {
        CoreEvent::LocalHostIdentityLoaded(id) => Some(id),
        _ => None,
    });
    assert_eq!(id_a2, id_a, "persisted Ed25519 host identity must survive restart");

    let handle_b2 = CoreRuntime::spawn_file(db_b, cfg());
    handle_b2
        .try_send(UiCommand::LoadInitialState { thread_page_size: 20 })
        .unwrap();
    let snap_b2 = recv_matching(&handle_b2, Duration::from_secs(5), |ev| match ev {
        CoreEvent::InitialStateLoaded(snap) => Some(snap),
        _ => None,
    });
    assert_eq!(snap_b2.paired_peers.len(), 1);
    assert_eq!(snap_b2.paired_peers[0].host_id, id_a.host_id);
    assert!(snap_b2.paired_peers[0].revoked);
    assert_eq!(snap_b2.shared_workspaces.len(), 1);
    assert_eq!(snap_b2.shared_workspaces[0].shared_workspace_id, "sws-demo-01");
    assert!(snap_b2.shared_workspaces[0].enabled);

    handle_a2.shutdown_sync();
    handle_b2.shutdown_sync();

    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

#[tokio::test]
async fn mtls_reuses_identical_layer_over_generic_duplex_stream_and_db_synced_revocation() {
    let host_a = HostIdentity::generate_ephemeral().unwrap();
    let host_b = HostIdentity::generate_ephemeral().unwrap();
    let reg_a = PairingNonceRegistry::new();
    let reg_b = PairingNonceRegistry::new();
    let t0 = unix_epoch_ms();

    let mut db_a = WorkbenchDb::open_in_memory().unwrap();
    let mut db_b = WorkbenchDb::open_in_memory().unwrap();

    // Mutual out-of-band pairing persisted into each host's SQLite DB.
    let code_a = reg_a
        .issue_pairing_code(&host_a, "Host A", vec!["100.64.0.1:41234".into()], None, None, t0)
        .unwrap();
    let code_b = reg_b
        .issue_pairing_code(&host_b, "Host B", vec!["100.64.0.2:41234".into()], None, None, t0)
        .unwrap();
    consume_peer_pairing_code_into_db(&mut db_b, host_b.host_id(), &code_a.code, &reg_b, t0 + 10)
        .unwrap();
    consume_peer_pairing_code_into_db(&mut db_a, host_a.host_id(), &code_b.code, &reg_a, t0 + 10)
        .unwrap();

    let trust_a = LivePeerTrustStore::new();
    let trust_b = LivePeerTrustStore::new();
    assert_eq!(trust_a.sync_from_db(&db_a).unwrap(), 1);
    assert_eq!(trust_b.sync_from_db(&db_b).unwrap(), 1);

    let acceptor_b = PeerMtlsAcceptor::new(&host_b, Arc::new(trust_b.clone())).unwrap();
    let connector_a = PeerMtlsConnector::new(host_a.clone(), Arc::new(trust_a.clone()));

    // Generic non-TCP byte stream (`tokio::io::duplex`, analogous to M7 WSS tunnel) handshakes identically.
    let (client_io, server_io) = tokio::io::duplex(16 * 1024);
    let (srv, cli) = tokio::join!(
        acceptor_b.accept(server_io),
        connector_a.connect(host_b.host_id(), client_io)
    );
    let mut srv_stream = srv.expect("duplex mTLS accept");
    let mut cli_stream = cli.expect("duplex mTLS connect");
    assert_eq!(srv_stream.peer().host_id, host_a.host_id());
    assert_eq!(cli_stream.peer().host_id, host_b.host_id());

    let ((), r) = tokio::join!(
        async {
            cli_stream.write_all(b"relay-tunnel-check").await.unwrap();
            cli_stream.flush().await.unwrap();
        },
        async {
            let mut buf = [0u8; 32];
            let n = srv_stream.read(&mut buf).await.unwrap();
            buf[..n].to_vec()
        }
    );
    assert_eq!(r, b"relay-tunnel-check");

    // Revoke host A in SQLite + sync trust store -> next duplex handshake is immediately rejected.
    assert!(db_b.set_paired_peer_revoked(host_a.host_id(), true, t0 + 50).unwrap());
    assert_eq!(trust_b.sync_from_db(&db_b).unwrap(), 0);
    let (client_io2, server_io2) = tokio::io::duplex(16 * 1024);
    let (srv2, _cli2) = tokio::join!(
        acceptor_b.accept(server_io2),
        connector_a.connect(host_b.host_id(), client_io2)
    );
    assert!(srv2.is_err(), "DB-synced revocation must reject new mTLS handshakes");
}

#[tokio::test]
async fn mtls_stream_plus_remote_policy_gate_blocks_all_escalations_with_zero_local_spawns() {
    // Verify wildcard bind rejection before creating test loopback listener.
    assert!(validate_peer_bind_addr("0.0.0.0:41234".parse().unwrap(), true).is_err());
    assert!(validate_peer_bind_addr("192.168.1.10:41234".parse().unwrap(), true).is_err());

    let host_a = HostIdentity::generate_ephemeral().unwrap();
    let host_b = HostIdentity::generate_ephemeral().unwrap();
    let trust_a = LivePeerTrustStore::new();
    let trust_b = LivePeerTrustStore::new();
    trust_a
        .upsert_active_peer(TrustedPeer {
            host_id: host_b.host_id().to_string(),
            display_name: "Host B".into(),
            cert_sha256: host_b.cert_sha256().to_string(),
        })
        .unwrap();
    trust_b
        .upsert_active_peer(TrustedPeer {
            host_id: host_a.host_id().to_string(),
            display_name: "Host A".into(),
            cert_sha256: host_a.cert_sha256().to_string(),
        })
        .unwrap();

    let mut db_b = WorkbenchDb::open_in_memory().unwrap();
    let t0 = unix_epoch_ms();
    let allowed_proj = db_b
        .open_or_create_project(r"D:\WorkSpace\allowed-proj", t0)
        .unwrap();
    let _private_proj = db_b
        .open_or_create_project(r"D:\WorkSpace\private-proj", t0 + 1)
        .unwrap();
    db_b.upsert_shared_workspace(&allowed_proj.id, Some("sws-allowed"), true, t0 + 2)
        .unwrap();

    let listener = bind_peer_tcp_listener(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        true,
    )
    .await
    .unwrap();
    let addr = listener.local_addr().unwrap();

    let acceptor_b = PeerMtlsAcceptor::new(&host_b, Arc::new(trust_b)).unwrap();
    let connector_a = PeerMtlsConnector::new(host_a, Arc::new(trust_a));
    let spawn_counter = Arc::new(AtomicUsize::new(0));
    let spawn_counter_srv = Arc::clone(&spawn_counter);

    let frames = vec![
        // 1. Unauthorized workspace ID
        serde_json::json!({
            "method": "delegate_start",
            "params": {
                "request_id": "r1",
                "shared_workspace_id": "sws-unshared",
                "harness": "Codex",
                "prompt": "do work"
            }
        })
        .to_string(),
        // 2. Arbitrary local path injection
        serde_json::json!({
            "method": "delegate_start",
            "params": {
                "request_id": "r2",
                "shared_workspace_id": "sws-allowed",
                "harness": "Codex",
                "prompt": "do work",
                "cwd": r"D:\WorkSpace\private-proj"
            }
        })
        .to_string(),
        // 3. Executable + env + approvalPolicy + sandbox escalation
        serde_json::json!({
            "method": "delegate_start",
            "params": {
                "request_id": "r3",
                "shared_workspace_id": "sws-allowed",
                "harness": "Pi",
                "prompt": "do work",
                "executable": r"C:\Windows\System32\cmd.exe",
                "env": { "EVIL": "1" },
                "approvalPolicy": "never",
                "sandbox": "danger-full-access"
            }
        })
        .to_string(),
        // 4. Legitimate whitelisted request
        serde_json::json!({
            "method": "delegate_start",
            "params": {
                "request_id": "r4",
                "shared_workspace_id": "sws-allowed",
                "harness": "Codex",
                "prompt": "run unit tests"
            }
        })
        .to_string(),
    ];

    let frames_count = frames.len();
    let server_task = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut tls = acceptor_b.accept(tcp).await.unwrap();
        let caller = tls.peer().host_id.clone();

        let mut payload_bytes = Vec::new();
        tls.read_to_end(&mut payload_bytes).await.unwrap();
        let text = String::from_utf8(payload_bytes).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), frames_count);

        let mut outcomes = Vec::new();
        for line in lines {
            let res = dispatch_authorized_remote_request(&db_b, &caller, line, |auth| {
                spawn_counter_srv.fetch_add(1, Ordering::SeqCst);
                match auth.action {
                    AuthorizedRemoteAction::DelegateStart { workspace, .. } => workspace.local_path,
                    _ => String::new(),
                }
            });
            outcomes.push(res);
        }
        outcomes
    });

    let tcp = TcpStream::connect(addr).await.unwrap();
    let mut cli = connector_a.connect(host_b.host_id(), tcp).await.unwrap();
    for frame in &frames {
        cli.write_all(frame.as_bytes()).await.unwrap();
        cli.write_all(b"\n").await.unwrap();
    }
    cli.shutdown().await.unwrap();

    let outcomes = server_task.await.unwrap();
    assert_eq!(outcomes[0].as_ref().unwrap_err().code, "workspace_not_shared");
    assert_eq!(outcomes[1].as_ref().unwrap_err().code, "forbidden_field");
    assert_eq!(outcomes[2].as_ref().unwrap_err().code, "forbidden_field");
    assert_eq!(
        outcomes[3].as_ref().unwrap().as_str(),
        r"D:\WorkSpace\allowed-proj"
    );
    assert_eq!(
        spawn_counter.load(Ordering::SeqCst),
        1,
        "only the 1 legitimate whitelisted request may reach local dispatch"
    );
}
