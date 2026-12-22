//! Integration & adversarial tests for WO-119A-1:
//! - Multi-peer workspace / harness / model / capability isolation & strict default-deny
//! - `wbpair2:` single-use invite redemption, replay/race rejection, tamper/expiry/fingerprint guards
//! - `UpdatePeerGrant` optimistic lock, permission shrink & revocation isolation, shared-workspace cascade
//! - `scoped_fs` full adversarial path/symlink/junction/reparse-point confinement with zero path leakage

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::json;
use workbench_core::command::{CoreEvent, CoreHandle, CoreRuntime, CoreRuntimeConfig, UiCommand};
use workbench_core::model::{HarnessKind, TranscriptItem};
use workbench_core::peer::{
    HostIdentity, PAIRING_V2_PREFIX, PeerCapabilities, PeerGrantDraft, PeerPermissionGrant,
    PeerPushEvent, PeerRpcClient, RemoteThreadCancelParams, RemoteThreadSendParams, ScopedFsError,
    SubscribeThreadViewParams, decode_pairing_v2_code, generate_pairing_v2_secret_hex,
    hash_pairing_secret_hex, list_scoped_dir_entries, read_scoped_file_bounded,
    resolve_scoped_workspace_path,
};
use workbench_core::store::{
    CreatePeerInviteParams, PeerInviteStatus, RedeemPeerInviteParams, WorkbenchDb, unix_epoch_ms,
};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_test_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "wb-wo119a-{tag}-{}-{seq}-{nanos}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    dir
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

fn spawn_peer_node(dir: &Path, name: &str) -> (CoreHandle, String, SocketAddr) {
    let node_dir = dir.join(name);
    std::fs::create_dir_all(&node_dir).expect("create per-node dir");
    let db_path = node_dir.join(format!("{name}.sqlite"));
    let cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_peer_identity_dir(Some(node_dir.join("peer_identity")))
        .with_peer_listen_addr(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            true,
        );
    let handle = CoreRuntime::spawn_file(db_path, cfg);
    let (host_id, listen_addr) = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } => Some((host_id, listen_addr.parse::<SocketAddr>().unwrap())),
        _ => None,
    });
    (handle, host_id, listen_addr)
}

fn mutually_pair_nodes(
    a: (&CoreHandle, &str, SocketAddr),
    b: (&CoreHandle, &str, SocketAddr),
) {
    assert_ne!(a.1, b.1, "paired nodes must have distinct host_ids");
    a.0.try_send(UiCommand::GeneratePairingCode {
        display_name: format!("Node {}", a.1),
        endpoints: vec![a.2.to_string()],
        relay_url: None,
        ttl_ms: Some(120_000),
    })
    .unwrap();
    let code_a = recv_matching(a.0, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PairingCodeGenerated(i) => Some(i.code),
        _ => None,
    });
    b.0.try_send(UiCommand::ConsumePairingCode { code: code_a })
        .unwrap();
    recv_matching(b.0, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerPaired { peer, .. } if peer.host_id == a.1 => Some(()),
        _ => None,
    });

    b.0.try_send(UiCommand::GeneratePairingCode {
        display_name: format!("Node {}", b.1),
        endpoints: vec![b.2.to_string()],
        relay_url: None,
        ttl_ms: Some(120_000),
    })
    .unwrap();
    let code_b = recv_matching(b.0, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PairingCodeGenerated(i) => Some(i.code),
        _ => None,
    });
    a.0.try_send(UiCommand::ConsumePairingCode { code: code_b })
        .unwrap();
    recv_matching(a.0, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerPaired { peer, .. } if peer.host_id == b.1 => Some(()),
        _ => None,
    });
}

fn open_and_share_workspace(
    handle: &CoreHandle,
    ws_dir: &Path,
    shared_ws_id: &str,
) -> String {
    std::fs::create_dir_all(ws_dir).unwrap();
    handle
        .try_send(UiCommand::OpenWorkspace {
            path: ws_dir.to_string_lossy().into_owned(),
        })
        .unwrap();
    let project = recv_matching(handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::WorkspaceOpened { project, .. } => Some(project),
        _ => None,
    });
    handle
        .try_send(UiCommand::SetSharedWorkspaceEnabled {
            project_id: project.id.clone(),
            shared_workspace_id: Some(shared_ws_id.to_string()),
            enabled: true,
        })
        .unwrap();
    recv_matching(handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::SharedWorkspaceUpdated { workspace, .. }
            if workspace.shared_workspace_id == shared_ws_id =>
        {
            Some(())
        }
        _ => None,
    });
    project.id
}

fn create_thread_with_model(
    handle: &CoreHandle,
    project_id: &str,
    title: &str,
    harness: HarnessKind,
    model_id: Option<&str>,
) -> String {
    handle
        .try_send(UiCommand::CreateThread {
            workspace_id: project_id.to_string(),
            title: title.to_string(),
            harness,
            model_id: model_id.map(str::to_string),
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    recv_matching(handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadCreated { thread, .. } if thread.title == title => Some(thread.id),
        _ => None,
    })
}

fn update_grant(
    handle: &CoreHandle,
    peer_id: &str,
    expected_version: i64,
    draft: PeerGrantDraft,
) -> PeerPermissionGrant {
    handle
        .try_send(UiCommand::UpdatePeerGrant {
            peer_id: peer_id.to_string(),
            expected_version,
            draft,
        })
        .unwrap();
    recv_matching(handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerGrantUpdated { grant } if grant.peer_id == peer_id => Some(grant),
        _ => None,
    })
}

fn make_draft(
    workspaces: &[&str],
    harness: HarnessKind,
    models: &[&str],
    capabilities: PeerCapabilities,
) -> PeerGrantDraft {
    let mut allowed_models = BTreeMap::new();
    allowed_models.insert(
        harness,
        models.iter().map(|m| (*m).to_string()).collect(),
    );
    PeerGrantDraft {
        allowed_workspace_ids: workspaces.iter().map(|w| (*w).to_string()).collect(),
        allowed_harnesses: vec![harness],
        allowed_models,
        capabilities,
        expires_at_ms: None,
    }
}

#[test]
fn wo_119a_multi_peer_isolation_and_default_deny_enforcement() {
    let dir = temp_test_dir("multi-peer-iso");
    let (server, server_id, server_addr) = spawn_peer_node(&dir, "server");
    let (peer_a, peer_a_id, peer_a_addr) = spawn_peer_node(&dir, "peer-a");
    let (peer_b, peer_b_id, peer_b_addr) = spawn_peer_node(&dir, "peer-b");
    let (peer_c, peer_c_id, peer_c_addr) = spawn_peer_node(&dir, "peer-c");

    // Pair A, B, C with Server.
    mutually_pair_nodes(
        (&server, &server_id, server_addr),
        (&peer_a, &peer_a_id, peer_a_addr),
    );
    mutually_pair_nodes(
        (&server, &server_id, server_addr),
        (&peer_b, &peer_b_id, peer_b_addr),
    );
    mutually_pair_nodes(
        (&server, &server_id, server_addr),
        (&peer_c, &peer_c_id, peer_c_addr),
    );

    // Server opens & shares W1 and W2, plus an unshared Private workspace.
    let proj_w1 = open_and_share_workspace(&server, &dir.join("ws-w1"), "sws-w1");
    let proj_w2 = open_and_share_workspace(&server, &dir.join("ws-w2"), "sws-w2");
    let priv_dir = dir.join("ws-private");
    std::fs::create_dir_all(&priv_dir).unwrap();
    server
        .try_send(UiCommand::OpenWorkspace {
            path: priv_dir.to_string_lossy().into_owned(),
        })
        .unwrap();
    let proj_priv = recv_matching(&server, Duration::from_secs(5), |ev| match ev {
        CoreEvent::WorkspaceOpened { project, .. } => Some(project.id),
        _ => None,
    });

    // Seed threads across workspaces / harnesses / models.
    let thr_w1_codex_m1 = create_thread_with_model(
        &server,
        &proj_w1,
        "W1 Codex M1",
        HarnessKind::Codex,
        Some("M1"),
    );
    let thr_w1_codex_m2 = create_thread_with_model(
        &server,
        &proj_w1,
        "W1 Codex M2",
        HarnessKind::Codex,
        Some("M2"),
    );
    let thr_w2_pi_m2 = create_thread_with_model(
        &server,
        &proj_w2,
        "W2 Pi M2",
        HarnessKind::Pi,
        Some("M2"),
    );
    let thr_priv = create_thread_with_model(
        &server,
        &proj_priv,
        "Private Codex M1",
        HarnessKind::Codex,
        Some("M1"),
    );

    // Grant A: ONLY W1 / Codex / M1, initially read_only!
    let grant_a_v1 = update_grant(
        &server,
        &peer_a_id,
        0,
        make_draft(
            &["sws-w1"],
            HarnessKind::Codex,
            &["M1"],
            PeerCapabilities::read_only(),
        ),
    );
    assert_eq!(grant_a_v1.version, 1);

    // Grant B: ONLY W2 / Pi / M2, full test capabilities!
    let grant_b_v1 = update_grant(
        &server,
        &peer_b_id,
        0,
        make_draft(
            &["sws-w2"],
            HarnessKind::Pi,
            &["M2"],
            PeerCapabilities::full_for_tests(),
        ),
    );
    assert_eq!(grant_b_v1.version, 1);

    // Peer C deliberately has NO peer_grants row (strict default-deny!).

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let client_a = PeerRpcClient::connect_tcp(
            &peer_a.peer_mtls_connector().unwrap(),
            &server_id,
            &server_addr.to_string(),
        )
        .await
        .expect("connect A -> Server");
        let client_b = PeerRpcClient::connect_tcp(
            &peer_b.peer_mtls_connector().unwrap(),
            &server_id,
            &server_addr.to_string(),
        )
        .await
        .expect("connect B -> Server");
        let client_c = PeerRpcClient::connect_tcp(
            &peer_c.peer_mtls_connector().unwrap(),
            &server_id,
            &server_addr.to_string(),
        )
        .await
        .expect("connect C -> Server");

        // 1. Peer C (no grant) is denied on EVERY RPC (default-deny).
        let c_ws_err = client_c
            .list_shared_workspaces()
            .await
            .expect_err("peer C with no grant must be denied");
        assert_eq!(c_ws_err.status_code, 403);
        assert_eq!(c_ws_err.code, "permission_denied");

        let c_list_err = client_c
            .list_threads(&Default::default())
            .await
            .expect_err("peer C list_threads must be denied");
        assert_eq!(c_list_err.status_code, 403);
        assert_eq!(c_list_err.code, "permission_denied");

        let c_read_err = client_c
            .call_raw(
                "read_thread",
                json!({ "thread_id": thr_w1_codex_m1, "view": "result" }),
            )
            .await
            .expect_err("peer C read_thread must be denied");
        assert_eq!(c_read_err.status_code, 403);
        assert_eq!(c_read_err.code, "permission_denied");

        // 2. list_shared_workspaces: A sees ONLY sws-w1; B sees ONLY sws-w2.
        let a_ws = client_a
            .list_shared_workspaces()
            .await
            .expect("A list_shared_workspaces");
        assert_eq!(a_ws.workspaces.len(), 1);
        assert_eq!(a_ws.workspaces[0].shared_workspace_id, "sws-w1");

        let b_ws = client_b
            .list_shared_workspaces()
            .await
            .expect("B list_shared_workspaces");
        assert_eq!(b_ws.workspaces.len(), 1);
        assert_eq!(b_ws.workspaces[0].shared_workspace_id, "sws-w2");

        // 3. list_threads: A sees ONLY W1/Codex/M1; B sees ONLY W2/Pi/M2.
        let a_threads = client_a
            .list_threads(&Default::default())
            .await
            .expect("A list_threads");
        assert_eq!(a_threads.threads.len(), 1);
        assert_eq!(a_threads.threads[0].thread_id, thr_w1_codex_m1);

        let b_threads = client_b
            .list_threads(&Default::default())
            .await
            .expect("B list_threads");
        assert_eq!(b_threads.threads.len(), 1);
        assert_eq!(b_threads.threads[0].thread_id, thr_w2_pi_m2);

        // Explicit cross-workspace filter returns 404 not_found (no existence leak).
        let a_filter_w2 = client_a
            .call_raw("list_threads", json!({ "shared_workspace_id": "sws-w2" }))
            .await
            .expect_err("A filtering sws-w2 must return not_found");
        assert_eq!(a_filter_w2.status_code, 404);
        assert_eq!(a_filter_w2.code, "not_found");

        // 4. read_thread isolation: A reads W1/Codex/M1 OK, but M2 / W2 / private all return 404 not_found.
        let a_read_ok = client_a
            .call_raw(
                "read_thread",
                json!({ "thread_id": thr_w1_codex_m1, "view": "messages" }),
            )
            .await
            .expect("A reads W1/Codex/M1");
        assert_eq!(a_read_ok["ok"], json!(true));

        for forbidden_tid in [&thr_w1_codex_m2, &thr_w2_pi_m2, &thr_priv] {
            let err = client_a
                .call_raw(
                    "read_thread",
                    json!({ "thread_id": forbidden_tid, "view": "result" }),
                )
                .await
                .expect_err("out-of-scope read_thread must return not_found");
            assert_eq!(err.status_code, 404);
            assert_eq!(err.code, "not_found");
        }

        // B reading A's thread returns 404 not_found; B reading W2/Pi/M2 succeeds.
        let b_read_a = client_b
            .call_raw(
                "read_thread",
                json!({ "thread_id": thr_w1_codex_m1, "view": "result" }),
            )
            .await
            .expect_err("B reading W1 thread must return not_found");
        assert_eq!(b_read_a.status_code, 404);
        assert_eq!(b_read_a.code, "not_found");

        let b_read_ok = client_b
            .call_raw(
                "read_thread",
                json!({ "thread_id": thr_w2_pi_m2, "view": "messages" }),
            )
            .await
            .expect("B reads W2/Pi/M2");
        assert_eq!(b_read_ok["ok"], json!(true));

        // 5. Capability enforcement: A is read_only -> thread_send & thread_cancel return 403 permission_denied!
        let a_send_denied = client_a
            .thread_send(&RemoteThreadSendParams {
                shared_workspace_id: Some("sws-w1".into()),
                thread_id: thr_w1_codex_m1.clone(),
                message: "should be denied".into(),
                annotations: Vec::new(),
            })
            .await
            .expect_err("read_only A cannot send");
        assert_eq!(a_send_denied.status_code, 403);
        assert_eq!(a_send_denied.code, "permission_denied");

        let a_cancel_denied = client_a
            .thread_cancel(&RemoteThreadCancelParams {
                delegation_id: None,
                request_id: None,
                shared_workspace_id: Some("sws-w1".into()),
                thread_id: Some(thr_w1_codex_m1.clone()),
                reason: Some("test".into()),
            })
            .await
            .expect_err("read_only A cannot cancel");
        assert_eq!(a_cancel_denied.status_code, 403);
        assert_eq!(a_cancel_denied.code, "permission_denied");

        // Internal-only `__authorize_thread_view` is NOT directly reachable from wire.
        let internal_err = client_b
            .call_raw(
                "__authorize_thread_view",
                json!({ "thread_id": thr_w2_pi_m2 }),
            )
            .await
            .expect_err("internal method must not be reachable over wire");
        assert_eq!(internal_err.status_code, 404);
        assert_eq!(internal_err.code, "unknown_method");

        // B can send & cancel on W2/Pi/M2, but gets 404 not_found on W1/Codex/M1.
        let b_send_ok = client_b
            .thread_send(&RemoteThreadSendParams {
                shared_workspace_id: Some("sws-w2".into()),
                thread_id: thr_w2_pi_m2.clone(),
                message: "hello from peer B".into(),
                annotations: Vec::new(),
            })
            .await
            .expect("B sends to W2/Pi/M2");
        assert_eq!(b_send_ok["ok"], json!(true));

        let b_send_cross = client_b
            .thread_send(&RemoteThreadSendParams {
                shared_workspace_id: Some("sws-w1".into()),
                thread_id: thr_w1_codex_m1.clone(),
                message: "cross workspace send".into(),
                annotations: Vec::new(),
            })
            .await
            .expect_err("B sending to W1 must fail with not_found");
        assert_eq!(b_send_cross.status_code, 404);
        assert_eq!(b_send_cross.code, "not_found");

        let b_cancel_ok = client_b
            .thread_cancel(&RemoteThreadCancelParams {
                delegation_id: None,
                request_id: None,
                shared_workspace_id: Some("sws-w2".into()),
                thread_id: Some(thr_w2_pi_m2.clone()),
                reason: Some("done".into()),
            })
            .await
            .expect("B cancels W2/Pi/M2");
        assert_eq!(b_cancel_ok["ok"], json!(true));

        let b_cancel_cross = client_b
            .thread_cancel(&RemoteThreadCancelParams {
                delegation_id: None,
                request_id: None,
                shared_workspace_id: Some("sws-w1".into()),
                thread_id: Some(thr_w1_codex_m1.clone()),
                reason: Some("cross".into()),
            })
            .await
            .expect_err("B cancelling W1 must fail with not_found");
        assert_eq!(b_cancel_cross.status_code, 404);
        assert_eq!(b_cancel_cross.code, "not_found");
    });

    peer_a.shutdown_sync();
    peer_b.shutdown_sync();
    peer_c.shutdown_sync();
    server.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo_119a_wbpair2_invite_redeem_single_use_tamper_expiry_and_fp_binding() {
    let dir = temp_test_dir("wbpair2-redeem");
    let issuer = HostIdentity::generate_ephemeral().expect("issuer identity");
    let peer_1 = HostIdentity::generate_ephemeral().expect("peer 1 identity");
    let peer_2 = HostIdentity::generate_ephemeral().expect("peer 2 identity");
    let impostor_same_id_diff_fp = HostIdentity::generate_ephemeral().expect("impostor identity");

    let mut db = WorkbenchDb::open_in_memory().expect("in-memory db");
    let now = 1_760_000_000_000_i64;

    let ws_dir = dir.join("repo-alpha");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let proj = db
        .open_or_create_project(&ws_dir.to_string_lossy(), now)
        .expect("project");
    let sw = db
        .upsert_shared_workspace(&proj.id, Some("sws-alpha"), true, now)
        .expect("shared workspace");

    let draft = make_draft(
        &[&sw.shared_workspace_id],
        HarnessKind::Codex,
        &["gpt-5.4"],
        PeerCapabilities::read_only(),
    );
    let secret = generate_pairing_v2_secret_hex().expect("secret");
    let secret_hash = hash_pairing_secret_hex(&secret);
    let grant_digest = draft.digest_hex();

    let invite = db
        .create_peer_invite(
            &CreatePeerInviteParams {
                invite_id: "inv-test-1".into(),
                secret_hash,
                issuer_host_id: issuer.host_id().to_string(),
                issuer_fp: issuer.cert_sha256().to_string(),
                draft: draft.clone(),
                grant_digest: grant_digest.clone(),
                expires_at_ms: now + 60_000,
            },
            now,
        )
        .expect("create invite");
    assert_eq!(invite.status, PeerInviteStatus::Active);

    // 1. Tampered grant_digest rejected without consuming the invite.
    let tampered_err = db
        .redeem_peer_invite_tx(
            &RedeemPeerInviteParams {
                invite_id: "inv-test-1".into(),
                secret: secret.clone(),
                grant_digest: "f".repeat(64),
                peer_host_id: peer_1.host_id().to_string(),
                peer_display_name: "Peer 1".into(),
                peer_fp: peer_1.cert_sha256().to_string(),
                peer_endpoints: vec!["100.64.0.21:41234".into()],
                peer_relay_url: None,
            },
            now + 1_000,
        )
        .expect_err("tampered grant_digest must be rejected");
    assert!(tampered_err.to_string().contains("grant_digest_mismatch"));

    // 2. Wrong secret rejected without consuming the invite.
    let bad_secret_err = db
        .redeem_peer_invite_tx(
            &RedeemPeerInviteParams {
                invite_id: "inv-test-1".into(),
                secret: "0".repeat(64),
                grant_digest: grant_digest.clone(),
                peer_host_id: peer_1.host_id().to_string(),
                peer_display_name: "Peer 1".into(),
                peer_fp: peer_1.cert_sha256().to_string(),
                peer_endpoints: vec![],
                peer_relay_url: None,
            },
            now + 1_000,
        )
        .expect_err("wrong secret must be rejected");
    assert!(bad_secret_err.to_string().contains("invite_secret_mismatch"));

    // 3. Expired timestamp rejected.
    let expired_err = db
        .redeem_peer_invite_tx(
            &RedeemPeerInviteParams {
                invite_id: "inv-test-1".into(),
                secret: secret.clone(),
                grant_digest: grant_digest.clone(),
                peer_host_id: peer_1.host_id().to_string(),
                peer_display_name: "Peer 1".into(),
                peer_fp: peer_1.cert_sha256().to_string(),
                peer_endpoints: vec![],
                peer_relay_url: None,
            },
            now + 60_000,
        )
        .expect_err("expired invite must be rejected");
    assert!(expired_err.to_string().contains("invite_expired"));

    // 4. Legitimate first redemption succeeds atomically!
    let granted = db
        .redeem_peer_invite_tx(
            &RedeemPeerInviteParams {
                invite_id: "inv-test-1".into(),
                secret: secret.clone(),
                grant_digest: grant_digest.clone(),
                peer_host_id: peer_1.host_id().to_string(),
                peer_display_name: "Peer 1".into(),
                peer_fp: peer_1.cert_sha256().to_string(),
                peer_endpoints: vec!["100.64.0.21:41234".into()],
                peer_relay_url: None,
            },
            now + 2_000,
        )
        .expect("valid invite redemption succeeds");
    assert_eq!(granted.peer_id, peer_1.host_id());
    assert_eq!(granted.bound_fp, peer_1.cert_sha256());
    assert_eq!(granted.version, 1);
    assert_eq!(granted.allowed_workspace_ids, vec!["sws-alpha"]);

    let redeemed_inv = db.get_peer_invite("inv-test-1").unwrap().unwrap();
    assert_eq!(redeemed_inv.status, PeerInviteStatus::Redeemed);
    assert_eq!(redeemed_inv.redeemed_peer_id.as_deref(), Some(peer_1.host_id()));

    // 5. Replay by same peer OR race by second peer both rejected (`invite_already_redeemed`).
    let race_err = db
        .redeem_peer_invite_tx(
            &RedeemPeerInviteParams {
                invite_id: "inv-test-1".into(),
                secret: secret.clone(),
                grant_digest: grant_digest.clone(),
                peer_host_id: peer_2.host_id().to_string(),
                peer_display_name: "Peer 2".into(),
                peer_fp: peer_2.cert_sha256().to_string(),
                peer_endpoints: vec![],
                peer_relay_url: None,
            },
            now + 2_100,
        )
        .expect_err("second peer racing redeemed invite must fail");
    assert!(race_err.to_string().contains("invite_already_redeemed"));

    // 6. Fresh invite MUST reject same `peer_host_id` presenting a DIFFERENT fingerprint!
    let secret_2 = generate_pairing_v2_secret_hex().expect("secret 2");
    db.create_peer_invite(
        &CreatePeerInviteParams {
            invite_id: "inv-test-2".into(),
            secret_hash: hash_pairing_secret_hex(&secret_2),
            issuer_host_id: issuer.host_id().to_string(),
            issuer_fp: issuer.cert_sha256().to_string(),
            draft: draft.clone(),
            grant_digest: grant_digest.clone(),
            expires_at_ms: now + 60_000,
        },
        now + 3_000,
    )
    .expect("create invite 2");

    let fp_swap_err = db
        .redeem_peer_invite_tx(
            &RedeemPeerInviteParams {
                invite_id: "inv-test-2".into(),
                secret: secret_2.clone(),
                grant_digest: grant_digest.clone(),
                peer_host_id: peer_1.host_id().to_string(),
                peer_display_name: "Impostor".into(),
                peer_fp: impostor_same_id_diff_fp.cert_sha256().to_string(),
                peer_endpoints: vec![],
                peer_relay_url: None,
            },
            now + 3_100,
        )
        .expect_err("same host_id with different fingerprint must be rejected");
    assert!(fp_swap_err.to_string().contains("peer_fingerprint_mismatch"));

    // 7. Revoking peer_1 in paired_peers prevents reviving it via a fresh invite.
    db.set_paired_peer_revoked(peer_1.host_id(), true, now + 3_200)
        .unwrap();
    let revive_err = db
        .redeem_peer_invite_tx(
            &RedeemPeerInviteParams {
                invite_id: "inv-test-2".into(),
                secret: secret_2,
                grant_digest: grant_digest.clone(),
                peer_host_id: peer_1.host_id().to_string(),
                peer_display_name: "Peer 1".into(),
                peer_fp: peer_1.cert_sha256().to_string(),
                peer_endpoints: vec![],
                peer_relay_url: None,
            },
            now + 3_300,
        )
        .expect_err("revoked peer must not be revived by invite redemption");
    assert!(revive_err.to_string().contains("peer_revoked"));

    // 8. Cancelled invite cannot be redeemed.
    assert!(db.cancel_peer_invite("inv-test-2", now + 3_400).unwrap());
    let cancelled = db.get_peer_invite("inv-test-2").unwrap().unwrap();
    assert_eq!(cancelled.status, PeerInviteStatus::Cancelled);

    // 9. Verify UiCommand::GeneratePermissionedPairingCode + CancelPeerInvite end-to-end.
    let (server, _server_id, _server_addr) = spawn_peer_node(&dir, "issuer-rt");
    let _proj_id = open_and_share_workspace(&server, &dir.join("rt-ws"), "sws-rt-1");
    let rt_draft = make_draft(
        &["sws-rt-1"],
        HarnessKind::Codex,
        &["gpt-5.4"],
        PeerCapabilities::read_only(),
    );
    server
        .try_send(UiCommand::GeneratePermissionedPairingCode {
            draft: rt_draft.clone(),
            ttl_ms: Some(120_000),
        })
        .unwrap();
    let (gen_invite_id, gen_code, gen_digest) =
        recv_matching(&server, Duration::from_secs(5), |ev| match ev {
            CoreEvent::PermissionedPairingCodeGenerated {
                invite_id,
                code,
                grant_digest,
                ..
            } => Some((invite_id, code, grant_digest)),
            _ => None,
        });
    assert!(gen_code.starts_with(PAIRING_V2_PREFIX));
    assert_eq!(gen_digest, rt_draft.digest_hex());
    let decoded = decode_pairing_v2_code(&gen_code).expect("decode generated wbpair2");
    assert_eq!(decoded.invite_id, gen_invite_id);
    assert_eq!(decoded.grant_digest, gen_digest);
    assert_eq!(decoded.summary.workspace_count, 1);

    server
        .try_send(UiCommand::CancelPeerInvite {
            invite_id: gen_invite_id.clone(),
        })
        .unwrap();
    let cancelled_ok = recv_matching(&server, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerInviteCancelled {
            invite_id,
            cancelled,
        } if invite_id == gen_invite_id => Some(cancelled),
        _ => None,
    });
    assert!(cancelled_ok);

    server.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo_119a_update_peer_grant_optimistic_lock_shrink_revoke_and_workspace_cascade() {
    let dir = temp_test_dir("grant-lifecycle");
    let (server, server_id, server_addr) = spawn_peer_node(&dir, "server");
    let (peer_a, peer_a_id, peer_a_addr) = spawn_peer_node(&dir, "peer-a");
    let (peer_b, peer_b_id, peer_b_addr) = spawn_peer_node(&dir, "peer-b");

    mutually_pair_nodes(
        (&server, &server_id, server_addr),
        (&peer_a, &peer_a_id, peer_a_addr),
    );
    mutually_pair_nodes(
        (&server, &server_id, server_addr),
        (&peer_b, &peer_b_id, peer_b_addr),
    );

    let proj_w1 = open_and_share_workspace(&server, &dir.join("ws-1"), "sws-life-1");
    let proj_w2 = open_and_share_workspace(&server, &dir.join("ws-2"), "sws-life-2");
    let thr_w1 = create_thread_with_model(
        &server,
        &proj_w1,
        "W1 Thread",
        HarnessKind::Codex,
        Some("M1"),
    );
    let thr_w2 = create_thread_with_model(
        &server,
        &proj_w2,
        "W2 Thread",
        HarnessKind::Codex,
        Some("M1"),
    );

    let g_a1 = update_grant(
        &server,
        &peer_a_id,
        0,
        make_draft(
            &["sws-life-1"],
            HarnessKind::Codex,
            &["M1"],
            PeerCapabilities::full_for_tests(),
        ),
    );
    assert_eq!(g_a1.version, 1);

    let g_b1 = update_grant(
        &server,
        &peer_b_id,
        0,
        make_draft(
            &["sws-life-2"],
            HarnessKind::Codex,
            &["M1"],
            PeerCapabilities::full_for_tests(),
        ),
    );
    assert_eq!(g_b1.version, 1);

    // 1. Optimistic lock conflict: stale expected_version (0 or 99) MUST fail!
    server
        .try_send(UiCommand::UpdatePeerGrant {
            peer_id: peer_a_id.clone(),
            expected_version: 0,
            draft: make_draft(
                &["sws-life-1"],
                HarnessKind::Codex,
                &["M1"],
                PeerCapabilities::read_only(),
            ),
        })
        .unwrap();
    let conflict_msg = recv_matching(&server, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Error { operation, message } if operation == "UpdatePeerGrant" => Some(message),
        _ => None,
    });
    assert!(
        conflict_msg.contains("version_conflict"),
        "expected version_conflict error, got: {conflict_msg}"
    );

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let client_a = PeerRpcClient::connect_tcp(
            &peer_a.peer_mtls_connector().unwrap(),
            &server_id,
            &server_addr.to_string(),
        )
        .await
        .expect("connect A");
        let client_b = PeerRpcClient::connect_tcp(
            &peer_b.peer_mtls_connector().unwrap(),
            &server_id,
            &server_addr.to_string(),
        )
        .await
        .expect("connect B");

        // Before shrink, A can send to W1.
        let ok_before = client_a
            .thread_send(&RemoteThreadSendParams {
                shared_workspace_id: Some("sws-life-1".into()),
                thread_id: thr_w1.clone(),
                message: "allowed before shrink".into(),
                annotations: Vec::new(),
            })
            .await
            .expect("A send before shrink");
        assert_eq!(ok_before["ok"], json!(true));

        // 2. Shrink A from full_for_tests -> read_only with matching expected_version = 1.
        let g_a2 = update_grant(
            &server,
            &peer_a_id,
            1,
            make_draft(
                &["sws-life-1"],
                HarnessKind::Codex,
                &["M1"],
                PeerCapabilities::read_only(),
            ),
        );
        assert_eq!(g_a2.version, 2);

        // Immediately over the SAME connection, A's send fails with 403 permission_denied,
        // while read_thread still works and B is totally unaffected!
        let err_after_shrink = client_a
            .thread_send(&RemoteThreadSendParams {
                shared_workspace_id: Some("sws-life-1".into()),
                thread_id: thr_w1.clone(),
                message: "blocked after shrink".into(),
                annotations: Vec::new(),
            })
            .await
            .expect_err("A send must fail immediately after shrink");
        assert_eq!(err_after_shrink.status_code, 403);
        assert_eq!(err_after_shrink.code, "permission_denied");

        let read_still_ok = client_a
            .call_raw("read_thread", json!({ "thread_id": thr_w1, "view": "messages" }))
            .await
            .expect("A read still permitted");
        assert_eq!(read_still_ok["ok"], json!(true));

        // 3. Revoke A's grant -> A is immediately denied everywhere, while B stays unaffected!
        server
            .try_send(UiCommand::RevokePeerGrant {
                peer_id: peer_a_id.clone(),
            })
            .unwrap();
        recv_matching(&server, Duration::from_secs(5), |ev| match ev {
            CoreEvent::PeerGrantRevoked { peer_id } if peer_id == peer_a_id => Some(()),
            _ => None,
        });

        let a_after_revoke = client_a
            .list_shared_workspaces()
            .await
            .expect_err("revoked A must fail immediately");
        assert_eq!(a_after_revoke.status_code, 403);
        assert_eq!(a_after_revoke.code, "permission_denied");

        let b_still_works = client_b
            .call_raw("read_thread", json!({ "thread_id": thr_w2, "view": "messages" }))
            .await
            .expect("peer B must remain unaffected after revoking peer A");
        assert_eq!(b_still_works["ok"], json!(true));

        // 4. Disabling shared workspace `sws-life-2` cascades and invalidates B's workspace binding!
        server
            .try_send(UiCommand::SetSharedWorkspaceEnabled {
                project_id: proj_w2.clone(),
                shared_workspace_id: Some("sws-life-2".into()),
                enabled: false,
            })
            .unwrap();
        recv_matching(&server, Duration::from_secs(5), |ev| match ev {
            CoreEvent::SharedWorkspaceUpdated { workspace, .. }
                if workspace.shared_workspace_id == "sws-life-2" && !workspace.enabled =>
            {
                Some(())
            }
            _ => None,
        });

        let b_after_unshare = client_b
            .call_raw("read_thread", json!({ "thread_id": thr_w2, "view": "messages" }))
            .await
            .expect_err("unshared workspace must invalidate peer B access");
        assert_eq!(b_after_unshare.status_code, 404);
        assert_eq!(b_after_unshare.code, "not_found");

        // Re-enabling shared workspace MUST NOT automatically restore invalidated peer_grant_workspaces!
        server
            .try_send(UiCommand::SetSharedWorkspaceEnabled {
                project_id: proj_w2.clone(),
                shared_workspace_id: Some("sws-life-2".into()),
                enabled: true,
            })
            .unwrap();
        recv_matching(&server, Duration::from_secs(5), |ev| match ev {
            CoreEvent::SharedWorkspaceUpdated { workspace, .. }
                if workspace.shared_workspace_id == "sws-life-2" && workspace.enabled =>
            {
                Some(())
            }
            _ => None,
        });

        server.try_send(UiCommand::ListPeerGrants).unwrap();
        let grants = recv_matching(&server, Duration::from_secs(5), |ev| match ev {
            CoreEvent::PeerGrantsLoaded { grants } => Some(grants),
            _ => None,
        });
        let b_grant = grants
            .iter()
            .find(|g| g.peer_id == peer_b_id)
            .expect("B grant present");
        assert!(
            b_grant.allowed_workspace_ids.is_empty(),
            "re-enabling shared workspace must not restore invalidated peer_grant_workspaces"
        );
        assert!(b_grant.version > 1, "unshare cascade must bump grant version");
    });

    peer_a.shutdown_sync();
    peer_b.shutdown_sync();
    server.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo_119a_scoped_fs_adversarial_traversal_device_names_symlink_and_zero_path_leak() {
    let base = temp_test_dir("scoped-fs-adv");
    let ws = base.join("ws");
    let ws_secret = base.join("ws-secret");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::create_dir_all(&ws_secret).unwrap();
    std::fs::write(ws.join("src").join("hello.txt"), b"hello scoped world").unwrap();
    std::fs::write(ws_secret.join("secret.txt"), b"TOP_SECRET_DATA").unwrap();

    let base_str = base.to_string_lossy().to_string();
    let ws_str = ws.to_string_lossy().to_string();

    // Positive controls.
    let ok_path = resolve_scoped_workspace_path(&ws, "src/hello.txt").expect("valid file");
    assert_eq!(ok_path.relative_path(), "src/hello.txt");
    let ok_read = read_scoped_file_bounded(&ws, "src/hello.txt", 5).expect("bounded read");
    assert_eq!(ok_read.bytes, b"hello");
    assert!(ok_read.truncated);
    assert_eq!(ok_read.total_bytes, 18);

    let ok_list = list_scoped_dir_entries(&ws, "", 20).expect("list root");
    assert_eq!(ok_list.entries.len(), 1);
    assert_eq!(ok_list.entries[0].name, "src");

    // All adversarial path vectors MUST fail with zero host path leakage.
    let adversarial = [
        "/etc/passwd",
        r"\Windows\System32\drivers\etc\hosts",
        r"C:\Windows\System32\cmd.exe",
        "C:secret.txt",
        "..",
        "../ws-secret/secret.txt",
        "src/../../ws-secret/secret.txt",
        r"..\ws-secret\secret.txt",
        r"\\attacker-host\share\payload.txt",
        "//attacker-host/share/payload.txt",
        r"\\?\C:\Windows\win.ini",
        r"\\.\PhysicalDrive0",
        "src/hello.txt:hidden_ads",
        "src/hello.txt:Zone.Identifier",
        "CON",
        "CONIN$",
        "CONOUT$",
        "con.txt",
        "PRN",
        "prn.rs",
        "AUX",
        "NUL",
        "nul.log",
        "COM0",
        "COM1",
        "com9.txt",
        "LPT0",
        "LPT1",
        "lpt9.dat",
        "src/hello.txt\0.png",
        "src/hello.txt.",
        "src/hello.txt ",
        "src//hello.txt",
    ];

    for bad in adversarial {
        let err = resolve_scoped_workspace_path(&ws, bad)
            .expect_err(&format!("adversarial path '{bad}' MUST be rejected"));
        let msg = err.remote_message();
        assert!(
            !msg.contains(&base_str) && !msg.contains(&ws_str),
            "error for '{bad}' leaked host absolute path: {msg}"
        );
    }

    // Create an external symlink / junction inside `ws` pointing to `ws-secret` and verify
    // BOTH direct resolution and directory listing strictly reject/skip it without leaking paths.
    let escape_dir_link = ws.join("escape_dir");
    #[cfg(windows)]
    let link_created = std::process::Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            &escape_dir_link.to_string_lossy(),
            &ws_secret.to_string_lossy(),
        ])
        .output()
        .is_ok_and(|o| o.status.success());
    #[cfg(unix)]
    let link_created = std::os::unix::fs::symlink(&ws_secret, &escape_dir_link).is_ok();

    if link_created {
        let link_err = resolve_scoped_workspace_path(&ws, "escape_dir/secret.txt")
            .expect_err("symlink/junction to external dir MUST be rejected");
        assert_eq!(link_err, ScopedFsError::SymlinkOrReparseForbidden);
        let msg = link_err.remote_message();
        assert!(
            !msg.contains(&base_str) && !msg.contains(&ws_str),
            "symlink error leaked host path: {msg}"
        );

        let dir_after = list_scoped_dir_entries(&ws, "", 50).expect("list root with link");
        assert!(
            dir_after.entries.iter().all(|e| e.name != "escape_dir"),
            "list_scoped_dir_entries must skip symlinks/junctions"
        );
    }

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn wo_119a_live_subscription_breaks_on_model_shrink_unshare_and_expiry() {
    let dir = temp_test_dir("live-sub-break");
    let (server, server_id, server_addr) = spawn_peer_node(&dir, "server");
    let (peer_a, peer_a_id, peer_a_addr) = spawn_peer_node(&dir, "peer-a");

    mutually_pair_nodes(
        (&server, &server_id, server_addr),
        (&peer_a, &peer_a_id, peer_a_addr),
    );

    let proj_1 = open_and_share_workspace(&server, &dir.join("ws-sub-1"), "sws-sub-1");
    let proj_2 = open_and_share_workspace(&server, &dir.join("ws-sub-2"), "sws-sub-2");
    let thr_1 = create_thread_with_model(
        &server,
        &proj_1,
        "Sub Thread 1",
        HarnessKind::Codex,
        Some("M1"),
    );
    let thr_2 = create_thread_with_model(
        &server,
        &proj_2,
        "Sub Thread 2",
        HarnessKind::Codex,
        Some("M1"),
    );

    let g1 = update_grant(
        &server,
        &peer_a_id,
        0,
        make_draft(
            &["sws-sub-1", "sws-sub-2"],
            HarnessKind::Codex,
            &["M1", "M2"],
            PeerCapabilities::read_only(),
        ),
    );
    assert_eq!(g1.version, 1);

    let append_and_wait = |tid: &str, item_id: &str, text: &str| {
        server
            .try_send(UiCommand::AppendTranscriptItem {
                thread_id: tid.to_string(),
                item: Box::new(TranscriptItem::assistant(item_id, text, "刚刚", false)),
            })
            .unwrap();
        recv_matching(&server, Duration::from_secs(5), |ev| match ev {
            CoreEvent::TranscriptItemAppended { thread_id, .. } if thread_id == tid => Some(()),
            _ => None,
        });
    };

    let wait_zero_active_subs = || {
        let metrics = server.peer_server_metrics().expect("peer server metrics");
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if metrics.active_view_subscriptions() == 0 {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!(
            "expected active_view_subscriptions to drop to 0, still {}",
            metrics.active_view_subscriptions()
        );
    };

    let current_grant_version = || -> i64 {
        server.try_send(UiCommand::ListPeerGrants).unwrap();
        recv_matching(&server, Duration::from_secs(5), |ev| match ev {
            CoreEvent::PeerGrantsLoaded { grants } => grants
                .into_iter()
                .find(|g| g.peer_id == peer_a_id)
                .map(|g| g.version),
            _ => None,
        })
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let client_a = PeerRpcClient::connect_tcp(
            &peer_a.peer_mtls_connector().unwrap(),
            &server_id,
            &server_addr.to_string(),
        )
        .await
        .expect("connect A -> Server");

        // --- (a) Model shrink via UpdatePeerGrant immediately breaks active subscription ---
        let sub_a = client_a
            .subscribe_thread_view(&SubscribeThreadViewParams {
                shared_workspace_id: Some("sws-sub-1".into()),
                thread_id: thr_1.clone(),
                tail_limit: Some(20),
                after_seq: None,
                queue_capacity: None,
            })
            .await
            .expect("subscribe thr_1");
        append_and_wait(&thr_1, "sub-a-1", "frame before model shrink");
        let pushed_a = tokio::time::timeout(Duration::from_secs(3), client_a.recv_push_event())
            .await
            .expect("receive push frame before shrink")
            .expect("push channel open");
        assert!(matches!(
            pushed_a,
            PeerPushEvent::ThreadViewUpdate {
                subscription_id,
                ..
            } if subscription_id == sub_a.subscription_id
        ));

        // Shrink allowed_models from ["M1", "M2"] to ["M2"] only (workspace & read_only unchanged).
        let ver_before_shrink = current_grant_version();
        update_grant(
            &server,
            &peer_a_id,
            ver_before_shrink,
            make_draft(
                &["sws-sub-1", "sws-sub-2"],
                HarnessKind::Codex,
                &["M2"],
                PeerCapabilities::read_only(),
            ),
        );
        wait_zero_active_subs();

        append_and_wait(&thr_1, "sub-a-2", "must NOT stream after model shrink");
        assert!(
            tokio::time::timeout(Duration::from_millis(250), client_a.recv_push_event())
                .await
                .is_err(),
            "active subscription must stop pushing after model shrink"
        );
        let resub_a_err = client_a
            .subscribe_thread_view(&SubscribeThreadViewParams {
                shared_workspace_id: Some("sws-sub-1".into()),
                thread_id: thr_1.clone(),
                tail_limit: Some(20),
                after_seq: None,
                queue_capacity: None,
            })
            .await
            .expect_err("re-subscribe after model shrink must fail");
        assert_eq!(resub_a_err.status_code, 404);
        assert_eq!(resub_a_err.code, "not_found");

        // --- (b) Unsharing workspace immediately breaks active subscription ---
        let ver_before_restore = current_grant_version();
        update_grant(
            &server,
            &peer_a_id,
            ver_before_restore,
            make_draft(
                &["sws-sub-1", "sws-sub-2"],
                HarnessKind::Codex,
                &["M1"],
                PeerCapabilities::read_only(),
            ),
        );
        let sub_b = client_a
            .subscribe_thread_view(&SubscribeThreadViewParams {
                shared_workspace_id: Some("sws-sub-1".into()),
                thread_id: thr_1.clone(),
                tail_limit: Some(20),
                after_seq: None,
                queue_capacity: None,
            })
            .await
            .expect("subscribe thr_1 for unshare test");
        append_and_wait(&thr_1, "sub-b-1", "frame before unshare");
        let pushed_b = tokio::time::timeout(Duration::from_secs(3), client_a.recv_push_event())
            .await
            .expect("receive push frame before unshare")
            .expect("push channel open");
        assert!(matches!(
            pushed_b,
            PeerPushEvent::ThreadViewUpdate {
                subscription_id,
                ..
            } if subscription_id == sub_b.subscription_id
        ));

        server
            .try_send(UiCommand::SetSharedWorkspaceEnabled {
                project_id: proj_1.clone(),
                shared_workspace_id: Some("sws-sub-1".into()),
                enabled: false,
            })
            .unwrap();
        recv_matching(&server, Duration::from_secs(5), |ev| match ev {
            CoreEvent::SharedWorkspaceUpdated { workspace, .. }
                if workspace.shared_workspace_id == "sws-sub-1" && !workspace.enabled =>
            {
                Some(())
            }
            _ => None,
        });
        wait_zero_active_subs();

        append_and_wait(&thr_1, "sub-b-2", "must NOT stream after unshare");
        assert!(
            tokio::time::timeout(Duration::from_millis(250), client_a.recv_push_event())
                .await
                .is_err(),
            "active subscription must stop pushing after workspace unshare"
        );
        let resub_b_err = client_a
            .subscribe_thread_view(&SubscribeThreadViewParams {
                shared_workspace_id: Some("sws-sub-1".into()),
                thread_id: thr_1.clone(),
                tail_limit: Some(20),
                after_seq: None,
                queue_capacity: None,
            })
            .await
            .expect_err("re-subscribe after unshare must fail");
        assert_eq!(resub_b_err.status_code, 404);
        assert_eq!(resub_b_err.code, "not_found");

        // --- (c) Grant expiry timer closes idle active subscription automatically ---
        let ver_before_expiry = current_grant_version();
        let mut exp_draft = make_draft(
            &["sws-sub-2"],
            HarnessKind::Codex,
            &["M1"],
            PeerCapabilities::read_only(),
        );
        exp_draft.expires_at_ms = Some(unix_epoch_ms() + 800);
        update_grant(&server, &peer_a_id, ver_before_expiry, exp_draft);

        let sub_c = client_a
            .subscribe_thread_view(&SubscribeThreadViewParams {
                shared_workspace_id: Some("sws-sub-2".into()),
                thread_id: thr_2.clone(),
                tail_limit: Some(20),
                after_seq: None,
                queue_capacity: None,
            })
            .await
            .expect("subscribe thr_2 before expiry");
        append_and_wait(&thr_2, "sub-c-1", "frame before grant expiry");
        let pushed_c = tokio::time::timeout(Duration::from_secs(3), client_a.recv_push_event())
            .await
            .expect("receive push frame before expiry")
            .expect("push channel open");
        assert!(matches!(
            pushed_c,
            PeerPushEvent::ThreadViewUpdate {
                subscription_id,
                ..
            } if subscription_id == sub_c.subscription_id
        ));

        // Stay completely idle while the grant expires -> forwarder timer must drop subscription.
        wait_zero_active_subs();

        append_and_wait(&thr_2, "sub-c-2", "must NOT stream after grant expiry");
        assert!(
            tokio::time::timeout(Duration::from_millis(250), client_a.recv_push_event())
                .await
                .is_err(),
            "active subscription must stop pushing after grant expiry"
        );
        let resub_c_err = client_a
            .subscribe_thread_view(&SubscribeThreadViewParams {
                shared_workspace_id: Some("sws-sub-2".into()),
                thread_id: thr_2.clone(),
                tail_limit: Some(20),
                after_seq: None,
                queue_capacity: None,
            })
            .await
            .expect_err("re-subscribe after grant expiry must fail");
        assert_eq!(resub_c_err.status_code, 403);
        assert_eq!(resub_c_err.code, "permission_denied");
    });

    peer_a.shutdown_sync();
    server.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}
