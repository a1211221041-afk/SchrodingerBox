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
use workbench_core::model::{HarnessKind, ThinkingLevel, TranscriptItem};
use workbench_core::peer::{
    HostIdentity, PAIRING_V2_PREFIX, PeerCapabilities, PeerGrantDraft, PeerPermissionGrant,
    PeerPushEvent, PeerRpcClient, RemoteCreateThreadParams, RemoteGetCapabilitiesParams,
    RemoteResyncReason, RemoteThreadCancelParams, RemoteThreadSendParams,
    RemoteUpdateThreadConfigParams, ScopedFsError, SubscribeThreadViewParams,
    decode_pairing_v2_code, generate_pairing_v2_secret_hex, hash_pairing_secret_hex,
    list_scoped_dir_entries, read_scoped_file_bounded, resolve_scoped_workspace_path,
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

#[test]
fn wo_119c1_remote_create_thread_update_config_and_stop_enforce_grants() {
    let dir = temp_test_dir("wo119c1-p0-ops");
    let (server, server_id, server_addr) = spawn_peer_node(&dir, "server");
    let (peer_a, peer_a_id, peer_a_addr) = spawn_peer_node(&dir, "peer-a");

    mutually_pair_nodes(
        (&server, &server_id, server_addr),
        (&peer_a, &peer_a_id, peer_a_addr),
    );

    let _proj_p0 = open_and_share_workspace(&server, &dir.join("ws-p0"), "sws-p0");

    // Configure an explicit local default model & thinking level on server so we can prove
    // remote `create_thread` and `update_thread_config` NEVER fall back to or mutate local defaults.
    server
        .try_send(UiCommand::SetHarnessDefaults {
            harness: HarnessKind::Codex,
            model_id: Some("local-default-model".into()),
            thinking_level: Some(ThinkingLevel::Medium),
        })
        .unwrap();
    recv_matching(&server, Duration::from_secs(5), |ev| match ev {
        CoreEvent::HarnessDefaultsUpdated { defaults }
            if defaults
                .get(&HarnessKind::Codex)
                .and_then(|c| c.model_id.as_deref())
                == Some("local-default-model") =>
        {
            Some(())
        }
        _ => None,
    });

    // Grant v1: read_only on sws-p0 / Codex / ["M1", "M2"] (no create, no send, no config, no stop).
    let grant_v1 = update_grant(
        &server,
        &peer_a_id,
        0,
        make_draft(
            &["sws-p0"],
            HarnessKind::Codex,
            &["M1", "M2"],
            PeerCapabilities::read_only(),
        ),
    );

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let created_tid = rt.block_on(async {
        let client_a = PeerRpcClient::connect_tcp(
            &peer_a.peer_mtls_connector().unwrap(),
            &server_id,
            &server_addr.to_string(),
        )
        .await
        .expect("connect A -> Server");

        // 1. `get_capabilities` returns strictly the granted intersection.
        let caps = client_a
            .get_capabilities(&RemoteGetCapabilitiesParams {
                shared_workspace_id: Some("sws-p0".into()),
            })
            .await
            .expect("get_capabilities for sws-p0");
        assert_eq!(caps.host_id, server_id);
        assert_eq!(caps.shared_workspace_id.as_deref(), Some("sws-p0"));
        assert_eq!(caps.harnesses, vec![HarnessKind::Codex]);
        assert_eq!(
            caps.models_by_harness.get(&HarnessKind::Codex),
            Some(&vec!["M1".to_string(), "M2".to_string()])
        );
        assert!(!caps.capabilities.allow_create_thread);
        assert!(!caps.capabilities.allow_change_config);
        assert!(!caps.capabilities.allow_stop);

        // Unauthorized workspace query returns 404 not_found.
        let unauth_ws_caps = client_a
            .get_capabilities(&RemoteGetCapabilitiesParams {
                shared_workspace_id: Some("sws-other".into()),
            })
            .await
            .expect_err("ungranted workspace capabilities must return 404");
        assert_eq!(unauth_ws_caps.status_code, 404);

        // 2. `create_thread` without `allow_create_thread` is rejected with 403.
        let denied_create = client_a
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: "sws-p0".into(),
                harness: HarnessKind::Codex,
                model_id: Some("M1".into()),
                thinking_level: Some(ThinkingLevel::High),
                first_prompt: "should be denied".into(),
                client_op_id: Some("op-denied-1".into()),
                annotations: Vec::new(),
            })
            .await
            .expect_err("create_thread without allow_create_thread must fail");
        assert_eq!(denied_create.status_code, 403);
        assert_eq!(denied_create.code, "permission_denied");

        // 3. Grant v2: enable create_thread + send (still no change_config / stop).
        let mut caps_v2 = PeerCapabilities::read_only();
        caps_v2.allow_create_thread = true;
        caps_v2.allow_send = true;
        let grant_v2 = update_grant(
            &server,
            &peer_a_id,
            grant_v1.version,
            make_draft(&["sws-p0"], HarnessKind::Codex, &["M1", "M2"], caps_v2),
        );

        // Unauthorized model must be rejected with 403 (never silently accepted).
        let unauth_model_create = client_a
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: "sws-p0".into(),
                harness: HarnessKind::Codex,
                model_id: Some("local-default-model".into()),
                thinking_level: None,
                first_prompt: "try unauthorized model".into(),
                client_op_id: Some("op-unauth-model".into()),
                annotations: Vec::new(),
            })
            .await
            .expect_err("unauthorized model in create_thread must return 403");
        assert_eq!(unauth_model_create.status_code, 403);
        assert_eq!(unauth_model_create.code, "permission_denied");

        // Omitting model_id picks the grant's deterministic default ("M1"), NEVER server's local default.
        let created = client_a
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: "sws-p0".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: Some(ThinkingLevel::High),
                first_prompt: "远端新建普通会话首条消息".into(),
                client_op_id: Some("op-create-ok".into()),
                annotations: Vec::new(),
            })
            .await
            .expect("authorized create_thread succeeds");
        assert_eq!(created.host_id, server_id);
        assert_eq!(created.shared_workspace_id, "sws-p0");
        assert_eq!(created.harness, HarnessKind::Codex);
        assert_eq!(created.model_id.as_deref(), Some("M1"));
        assert_eq!(created.thinking_level, Some(ThinkingLevel::High));
        assert!(created.user_item_seq >= 1);

        // Verify the created thread is an ordinary thread (no fake delegation / parent lineage).
        let listed = client_a
            .list_threads(&Default::default())
            .await
            .expect("list threads after create_thread");
        let created_summary = listed
            .threads
            .iter()
            .find(|t| t.thread_id == created.thread_id)
            .expect("created thread listed");
        assert!(created_summary.parent_thread_id.is_none());
        assert!(created_summary.delegation_request_id.is_none());
        assert!(created_summary.delegation_phase.is_none());
        assert_eq!(created_summary.model_id.as_deref(), Some("M1"));
        assert_eq!(created_summary.thinking_level, Some(ThinkingLevel::High));

        // 4. `update_thread_config` without `allow_change_config` -> 403.
        let denied_cfg = client_a
            .update_thread_config(&RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some("sws-p0".into()),
                thread_id: created.thread_id.clone(),
                model_id: Some("M2".into()),
                thinking_level: Some(ThinkingLevel::Low),
            })
            .await
            .expect_err("update_thread_config without allow_change_config must return 403");
        assert_eq!(denied_cfg.status_code, 403);
        assert_eq!(denied_cfg.code, "permission_denied");

        // 5. `thread_cancel` without `allow_stop` -> 403.
        let denied_stop = client_a
            .thread_cancel(&RemoteThreadCancelParams {
                shared_workspace_id: Some("sws-p0".into()),
                delegation_id: None,
                request_id: None,
                thread_id: Some(created.thread_id.clone()),
                reason: Some("stop without grant".into()),
            })
            .await
            .expect_err("thread_cancel without allow_stop must return 403");
        assert_eq!(denied_stop.status_code, 403);
        assert_eq!(denied_stop.code, "permission_denied");

        // 6. Grant v3: enable change_config + stop.
        let mut caps_v3 = PeerCapabilities::read_only();
        caps_v3.allow_create_thread = true;
        caps_v3.allow_send = true;
        caps_v3.allow_change_config = true;
        caps_v3.allow_stop = true;
        update_grant(
            &server,
            &peer_a_id,
            grant_v2.version,
            make_draft(&["sws-p0"], HarnessKind::Codex, &["M1", "M2"], caps_v3),
        );

        // Switching to an unauthorized model still returns 403!
        let unauth_cfg = client_a
            .update_thread_config(&RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some("sws-p0".into()),
                thread_id: created.thread_id.clone(),
                model_id: Some("M-FORBIDDEN".into()),
                thinking_level: None,
            })
            .await
            .expect_err("update_thread_config to unauthorized model must return 403");
        assert_eq!(unauth_cfg.status_code, 403);
        assert_eq!(unauth_cfg.code, "permission_denied");

        // Switching to authorized model M2 + XHigh succeeds and persists on the thread only.
        let updated_cfg = client_a
            .update_thread_config(&RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some("sws-p0".into()),
                thread_id: created.thread_id.clone(),
                model_id: Some("M2".into()),
                thinking_level: Some(ThinkingLevel::XHigh),
            })
            .await
            .expect("authorized update_thread_config succeeds");
        assert_eq!(updated_cfg.thread_id, created.thread_id);
        assert_eq!(updated_cfg.model_id.as_deref(), Some("M2"));
        assert_eq!(updated_cfg.thinking_level, Some(ThinkingLevel::XHigh));

        let listed_after = client_a
            .list_threads(&Default::default())
            .await
            .expect("list threads after update_thread_config");
        let refreshed = listed_after
            .threads
            .iter()
            .find(|t| t.thread_id == created.thread_id)
            .expect("updated thread present");
        assert_eq!(refreshed.model_id.as_deref(), Some("M2"));
        assert_eq!(refreshed.thinking_level, Some(ThinkingLevel::XHigh));

        // Stopping with `allow_stop` succeeds.
        let stop_ok = client_a
            .thread_cancel(&RemoteThreadCancelParams {
                shared_workspace_id: Some("sws-p0".into()),
                delegation_id: None,
                request_id: None,
                thread_id: Some(created.thread_id.clone()),
                reason: Some("manual_stop".into()),
            })
            .await
            .expect("authorized thread_cancel succeeds");
        assert_eq!(stop_ok["ok"], json!(true));
        assert_eq!(stop_ok["cancelled"], json!(true));

        created.thread_id
    });

    // Verify server's local harness defaults were NEVER modified by remote create/config updates.
    server
        .try_send(UiCommand::LoadInitialState {
            thread_page_size: 20,
        })
        .unwrap();
    let server_snap = recv_matching(&server, Duration::from_secs(5), |ev| match ev {
        CoreEvent::InitialStateLoaded(snap) => Some(snap),
        _ => None,
    });
    let codex_default = server_snap
        .harness_defaults
        .get(&HarnessKind::Codex)
        .expect("server local codex defaults preserved");
    assert_eq!(
        codex_default.model_id.as_deref(),
        Some("local-default-model")
    );
    assert_eq!(codex_default.thinking_level, Some(ThinkingLevel::Medium));

    // Verify end-to-end local UiCommand -> CoreEvent roundtrip from peer_a:
    // CreateRemoteThread -> RemoteThreadOpened, UpdateRemoteThreadConfig -> RemoteThreadConfigUpdated,
    // StopRemoteThread -> RemoteThreadStopped, LoadRemoteTranscriptPage -> RemoteThreadResynced.
    peer_a
        .try_send(UiCommand::CreateRemoteThread {
            host_id: server_id.clone(),
            shared_workspace_id: "sws-p0".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: Some(ThinkingLevel::Low),
            first_prompt: "通过 UiCommand::CreateRemoteThread 新建远端会话".into(),
            annotations: Vec::new(),
        })
        .unwrap();
    let (opened_tid, opened_model, opened_thinking) =
        recv_matching(&peer_a, Duration::from_secs(5), |ev| match ev {
            CoreEvent::RemoteThreadOpened {
                host_id, thread, ..
            } if host_id == server_id && thread.thread_id != created_tid => Some((
                thread.thread_id,
                thread.model_id,
                thread.thinking_level,
            )),
            _ => None,
        });
    assert_eq!(opened_model.as_deref(), Some("M1"));
    assert_eq!(opened_thinking, Some(ThinkingLevel::Low));

    peer_a
        .try_send(UiCommand::UpdateRemoteThreadConfig {
            host_id: server_id.clone(),
            thread_id: opened_tid.clone(),
            shared_workspace_id: Some("sws-p0".into()),
            model_id: Some("M2".into()),
            thinking_level: Some(ThinkingLevel::High),
        })
        .unwrap();
    let (cfg_model, cfg_thinking) = recv_matching(&peer_a, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteThreadConfigUpdated {
            host_id,
            thread_id,
            model_id,
            thinking_level,
        } if host_id == server_id && thread_id == opened_tid => Some((model_id, thinking_level)),
        _ => None,
    });
    assert_eq!(cfg_model.as_deref(), Some("M2"));
    assert_eq!(cfg_thinking, Some(ThinkingLevel::High));

    peer_a
        .try_send(UiCommand::StopRemoteThread {
            host_id: server_id.clone(),
            thread_id: opened_tid.clone(),
        })
        .unwrap();
    recv_matching(&peer_a, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteThreadStopped { host_id, thread_id }
            if host_id == server_id && thread_id == opened_tid =>
        {
            Some(())
        }
        _ => None,
    });

    peer_a
        .try_send(UiCommand::LoadRemoteTranscriptPage {
            host_id: server_id.clone(),
            thread_id: opened_tid.clone(),
            shared_workspace_id: Some("sws-p0".into()),
            before_seq: Some(2),
            after_seq: None,
            limit: 20,
        })
        .unwrap();
    let resync_reason = recv_matching(&peer_a, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteThreadResynced {
            host_id,
            thread_id,
            reason,
            ..
        } if host_id == server_id && thread_id == opened_tid => Some(reason),
        _ => None,
    });
    assert!(matches!(
        resync_reason,
        RemoteResyncReason::OlderHistoryPage { .. }
    ));

    peer_a.shutdown_sync();
    server.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo_119c2_remote_list_dir_read_file_and_list_changes_enforce_grants_and_sandbox() {
    use workbench_core::model::{ToolCallRecord, ToolPayload, ToolStatus, UnifiedDiffFile};
    use workbench_core::peer::{
        RemoteListChangesParams, RemoteListDirParams, RemoteReadFileParams,
    };
    use workbench_core::theme::ToolCategory;

    let dir = temp_test_dir("wo119c2-files-diff");
    let (server, server_id, server_addr) = spawn_peer_node(&dir, "server");
    let (peer_a, peer_a_id, peer_a_addr) = spawn_peer_node(&dir, "peer-a");

    mutually_pair_nodes(
        (&server, &server_id, server_addr),
        (&peer_a, &peer_a_id, peer_a_addr),
    );

    // Prepare authorized workspace A, unauthorized workspace B, and an outside secret file.
    let ws_a_dir = dir.join("ws-files-a");
    let ws_b_dir = dir.join("ws-files-b");
    std::fs::create_dir_all(ws_a_dir.join("src")).unwrap();
    std::fs::create_dir_all(ws_a_dir.join("bin")).unwrap();
    std::fs::create_dir_all(&ws_b_dir).unwrap();
    std::fs::write(
        ws_a_dir.join("src").join("lib.rs"),
        "pub fn greet() -> &'static str {\n    \"hello remote\"\n}\n",
    )
    .unwrap();
    std::fs::write(ws_a_dir.join("README.md"), "# Remote Workspace\n").unwrap();
    std::fs::write(
        ws_a_dir.join("bin").join("sample.bin"),
        [0x89, 0x50, 0x4E, 0x47, 0x00, 0x01, 0x02, 0x03],
    )
    .unwrap();
    std::fs::write(ws_b_dir.join("other.txt"), "OTHER WORKSPACE").unwrap();
    std::fs::write(dir.join("secret.txt"), "TOP SECRET OUTSIDE ROOT").unwrap();

    let ws_a_str = ws_a_dir.to_string_lossy().to_string();
    let dir_str = dir.to_string_lossy().to_string();

    let proj_a = open_and_share_workspace(&server, &ws_a_dir, "sws-files-a");
    let _proj_b = open_and_share_workspace(&server, &ws_b_dir, "sws-files-b");

    let thr_a = create_thread_with_model(
        &server,
        &proj_a,
        "Files & Diff Thread",
        HarnessKind::Codex,
        Some("M1"),
    );

    // Append persisted confirmed diff (using a host absolute path inside ws_a_dir to verify
    // sanitization strips it to `src/lib.rs`), an unconfirmed diff, and a failed tool call diff.
    let confirmed_host_path = ws_a_dir.join("src").join("lib.rs");
    let confirmed_diff = UnifiedDiffFile::from_unified_diff(
        confirmed_host_path.to_string_lossy().to_string(),
        "@@ -1,2 +1,3 @@\n pub fn greet() -> &'static str {\n-    \"old\"\n+    \"hello remote\"\n }\n",
        true,
    );
    let unconfirmed_diff = UnifiedDiffFile::from_unified_diff(
        "src/unconfirmed.rs",
        "@@ -1,1 +1,1 @@\n-a\n+b\n",
        false,
    );
    let succeeded_tool = ToolCallRecord {
        id: "tool-diff-ok".into(),
        category: ToolCategory::Edit,
        tool_name: "apply_patch".into(),
        summary: "edit src/lib.rs".into(),
        status: ToolStatus::Succeeded,
        line_count: Some(3),
        duration_ms: Some(25),
        payload: ToolPayload::Diff {
            files: vec![confirmed_diff, unconfirmed_diff],
        },
        expanded: false,
    };
    server
        .try_send(UiCommand::AppendTranscriptItem {
            thread_id: thr_a.clone(),
            item: Box::new(TranscriptItem::ToolCall(succeeded_tool)),
        })
        .unwrap();
    recv_matching(&server, Duration::from_secs(5), |ev| match ev {
        CoreEvent::TranscriptItemAppended { thread_id, item }
            if thread_id == thr_a && item.item.id() == "tool-diff-ok" =>
        {
            Some(())
        }
        _ => None,
    });

    let failed_tool = ToolCallRecord {
        id: "tool-diff-failed".into(),
        category: ToolCategory::Edit,
        tool_name: "apply_patch".into(),
        summary: "failed edit".into(),
        status: ToolStatus::Failed,
        line_count: Some(1),
        duration_ms: Some(10),
        payload: ToolPayload::Diff {
            files: vec![UnifiedDiffFile::from_unified_diff(
                "src/failed.rs",
                "@@ -1,1 +1,1 @@\n-x\n+y\n",
                true,
            )],
        },
        expanded: false,
    };
    server
        .try_send(UiCommand::AppendTranscriptItem {
            thread_id: thr_a.clone(),
            item: Box::new(TranscriptItem::ToolCall(failed_tool)),
        })
        .unwrap();
    recv_matching(&server, Duration::from_secs(5), |ev| match ev {
        CoreEvent::TranscriptItemAppended { thread_id, item }
            if thread_id == thr_a && item.item.id() == "tool-diff-failed" =>
        {
            Some(())
        }
        _ => None,
    });

    // Grant v1: sws-files-a with list/read threads ONLY (allow_read_files=false, allow_read_diff=false).
    let mut caps_v1 = PeerCapabilities::none();
    caps_v1.allow_list_threads = true;
    caps_v1.allow_read_thread = true;
    let grant_v1 = update_grant(
        &server,
        &peer_a_id,
        0,
        make_draft(&["sws-files-a"], HarnessKind::Codex, &["M1"], caps_v1),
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
        .expect("connect A -> Server");

        // 1. Without allow_read_files / allow_read_diff, all three RPCs return 403 permission_denied.
        let denied_dir = client_a
            .list_dir(&RemoteListDirParams {
                shared_workspace_id: "sws-files-a".into(),
                relative_path: None,
                limit: None,
            })
            .await
            .expect_err("list_dir without allow_read_files must be denied");
        assert_eq!(denied_dir.status_code, 403);
        assert_eq!(denied_dir.code, "permission_denied");

        let denied_read = client_a
            .read_file(&RemoteReadFileParams {
                shared_workspace_id: "sws-files-a".into(),
                relative_path: "src/lib.rs".into(),
                max_bytes: None,
            })
            .await
            .expect_err("read_file without allow_read_files must be denied");
        assert_eq!(denied_read.status_code, 403);
        assert_eq!(denied_read.code, "permission_denied");

        let denied_changes = client_a
            .list_changes(&RemoteListChangesParams {
                thread_id: thr_a.clone(),
                shared_workspace_id: Some("sws-files-a".into()),
            })
            .await
            .expect_err("list_changes without allow_read_diff must be denied");
        assert_eq!(denied_changes.status_code, 403);
        assert_eq!(denied_changes.code, "permission_denied");

        // 2. Grant v2: enable allow_read_files ONLY (keep allow_read_diff=false).
        let mut caps_v2 = PeerCapabilities::none();
        caps_v2.allow_list_threads = true;
        caps_v2.allow_read_thread = true;
        caps_v2.allow_read_files = true;
        let grant_v2 = update_grant(
            &server,
            &peer_a_id,
            grant_v1.version,
            make_draft(&["sws-files-a"], HarnessKind::Codex, &["M1"], caps_v2),
        );

        let root_listing = client_a
            .list_dir(&RemoteListDirParams {
                shared_workspace_id: "sws-files-a".into(),
                relative_path: None,
                limit: Some(50),
            })
            .await
            .expect("list_dir root succeeds with allow_read_files");
        let root_json = serde_json::to_string(&root_listing).unwrap();
        assert!(!root_json.contains(&ws_a_str) && !root_json.contains(&dir_str));
        let names: Vec<&str> = root_listing
            .entries
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(names, vec!["bin", "src", "README.md"]);

        let src_listing = client_a
            .list_dir(&RemoteListDirParams {
                shared_workspace_id: "sws-files-a".into(),
                relative_path: Some("src".into()),
                limit: Some(50),
            })
            .await
            .expect("list_dir src succeeds");
        assert_eq!(src_listing.relative_path, "src");
        assert_eq!(src_listing.entries.len(), 1);
        assert_eq!(src_listing.entries[0].relative_path, "src/lib.rs");
        assert!(!src_listing.entries[0].is_dir);

        let file_resp = client_a
            .read_file(&RemoteReadFileParams {
                shared_workspace_id: "sws-files-a".into(),
                relative_path: "src/lib.rs".into(),
                max_bytes: None,
            })
            .await
            .expect("read_file inside workspace succeeds");
        let file_json = serde_json::to_string(&file_resp).unwrap();
        assert!(!file_json.contains(&ws_a_str) && !file_json.contains(&dir_str));
        assert_eq!(file_resp.relative_path, "src/lib.rs");
        assert!(file_resp.content.contains("hello remote"));
        assert!(!file_resp.truncated);
        assert!(!file_resp.is_binary);

        // Bounded truncation & binary detection.
        let trunc_resp = client_a
            .read_file(&RemoteReadFileParams {
                shared_workspace_id: "sws-files-a".into(),
                relative_path: "src/lib.rs".into(),
                max_bytes: Some(12),
            })
            .await
            .expect("bounded read_file succeeds");
        assert!(trunc_resp.truncated);
        assert_eq!(trunc_resp.content.len(), 12);
        assert!(trunc_resp.total_bytes > 12);

        let bin_resp = client_a
            .read_file(&RemoteReadFileParams {
                shared_workspace_id: "sws-files-a".into(),
                relative_path: "bin/sample.bin".into(),
                max_bytes: None,
            })
            .await
            .expect("binary read_file marks is_binary");
        assert!(bin_resp.is_binary);
        assert!(bin_resp.content.is_empty());

        // Traversal, absolute path, reserved device name, and cross-workspace ID all rejected with zero path leakage.
        let bad_paths = [
            "../secret.txt".to_string(),
            ws_a_dir.join("src").join("lib.rs").to_string_lossy().to_string(),
            "CON".to_string(),
        ];
        for bad in &bad_paths {
            let err = client_a
                .read_file(&RemoteReadFileParams {
                    shared_workspace_id: "sws-files-a".into(),
                    relative_path: bad.clone(),
                    max_bytes: None,
                })
                .await
                .expect_err(&format!("adversarial path '{bad}' must be rejected"));
            assert!(
                !err.message.contains(&ws_a_str) && !err.message.contains(&dir_str),
                "error leaked host path: {}",
                err.message
            );
        }

        let cross_ws_err = client_a
            .list_dir(&RemoteListDirParams {
                shared_workspace_id: "sws-files-b".into(),
                relative_path: None,
                limit: None,
            })
            .await
            .expect_err("cross-workspace list_dir must be rejected");
        assert_eq!(cross_ws_err.status_code, 404);
        assert!(!cross_ws_err.message.contains(&ws_a_str) && !cross_ws_err.message.contains(&dir_str));

        // list_changes is still denied until allow_read_diff is granted.
        let still_denied_changes = client_a
            .list_changes(&RemoteListChangesParams {
                thread_id: thr_a.clone(),
                shared_workspace_id: Some("sws-files-a".into()),
            })
            .await
            .expect_err("list_changes still denied without allow_read_diff");
        assert_eq!(still_denied_changes.status_code, 403);
        assert_eq!(still_denied_changes.code, "permission_denied");

        // 3. Grant v3: enable allow_read_diff as well.
        let mut caps_v3 = PeerCapabilities::none();
        caps_v3.allow_list_threads = true;
        caps_v3.allow_read_thread = true;
        caps_v3.allow_read_files = true;
        caps_v3.allow_read_diff = true;
        update_grant(
            &server,
            &peer_a_id,
            grant_v2.version,
            make_draft(&["sws-files-a"], HarnessKind::Codex, &["M1"], caps_v3),
        );

        let changes_resp = client_a
            .list_changes(&RemoteListChangesParams {
                thread_id: thr_a.clone(),
                shared_workspace_id: Some("sws-files-a".into()),
            })
            .await
            .expect("list_changes succeeds with allow_read_diff");
        let changes_json = serde_json::to_string(&changes_resp).unwrap();
        assert!(!changes_json.contains(&ws_a_str) && !changes_json.contains(&dir_str));
        assert_eq!(changes_resp.changes.len(), 1);
        assert_eq!(changes_resp.changes[0].relative_path, "src/lib.rs");
        assert_eq!(changes_resp.changes[0].additions, 1);
        assert_eq!(changes_resp.changes[0].deletions, 1);
        assert!(
            changes_resp.changes[0]
                .diff_preview
                .as_deref()
                .is_some_and(|p| p.contains("hello remote"))
        );
    });

    // 4. End-to-end local UiCommand -> CoreEvent roundtrips from peer_a.
    peer_a
        .try_send(UiCommand::LoadRemoteWorkspaceDir {
            host_id: server_id.clone(),
            shared_workspace_id: "sws-files-a".into(),
            relative_path: Some("src".into()),
        })
        .unwrap();
    let dir_entries = recv_matching(&peer_a, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteWorkspaceDirLoaded {
            host_id,
            shared_workspace_id,
            relative_path,
            entries,
        } if host_id == server_id
            && shared_workspace_id == "sws-files-a"
            && relative_path == "src" =>
        {
            Some(entries)
        }
        _ => None,
    });
    assert_eq!(dir_entries.len(), 1);
    assert_eq!(dir_entries[0].relative_path, "src/lib.rs");

    peer_a
        .try_send(UiCommand::ReadRemoteWorkspaceFile {
            host_id: server_id.clone(),
            shared_workspace_id: "sws-files-a".into(),
            relative_path: "src/lib.rs".into(),
        })
        .unwrap();
    let (file_content, file_is_bin) = recv_matching(&peer_a, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteWorkspaceFileLoaded {
            host_id,
            shared_workspace_id,
            relative_path,
            content,
            is_binary,
            ..
        } if host_id == server_id
            && shared_workspace_id == "sws-files-a"
            && relative_path == "src/lib.rs" =>
        {
            Some((content, is_binary))
        }
        _ => None,
    });
    assert!(!file_is_bin);
    assert!(file_content.contains("hello remote"));

    peer_a
        .try_send(UiCommand::LoadRemoteThreadChanges {
            host_id: server_id.clone(),
            thread_id: thr_a.clone(),
            shared_workspace_id: Some("sws-files-a".into()),
        })
        .unwrap();
    let loaded_changes = recv_matching(&peer_a, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteThreadChangesLoaded {
            host_id,
            thread_id,
            changes,
        } if host_id == server_id && thread_id == thr_a => Some(changes),
        _ => None,
    });
    assert_eq!(loaded_changes.len(), 1);
    assert_eq!(loaded_changes[0].relative_path, "src/lib.rs");

    peer_a.shutdown_sync();
    server.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo_130_sbpair2_prefix_and_legacy_wbpair2_compat() {
    use workbench_core::peer::{
        LEGACY_PAIRING_CODE_PREFIX, LEGACY_PAIRING_V2_PREFIX, PAIRING_CODE_PREFIX,
        PAIRING_CODE_VERSION, PAIRING_V2_VERSION, PairingPayload, PairingV2Payload,
        PairingV2Summary, decode_pairing_code, encode_pairing_code, encode_pairing_v2_code,
    };

    assert_eq!(PAIRING_V2_PREFIX, "sbpair2:");
    assert_eq!(LEGACY_PAIRING_V2_PREFIX, "wbpair2:");
    assert_eq!(PAIRING_CODE_PREFIX, "sbpair1:");
    assert_eq!(LEGACY_PAIRING_CODE_PREFIX, "wbpair1:");

    let host = HostIdentity::generate_ephemeral().expect("host identity");
    let draft = make_draft(
        &["sws-compat-1"],
        HarnessKind::Codex,
        &["gpt-5.4"],
        PeerCapabilities::read_only(),
    );
    let secret = generate_pairing_v2_secret_hex().expect("secret");
    let payload_v2 = PairingV2Payload {
        version: PAIRING_V2_VERSION,
        invite_id: "inv-compat-1".into(),
        secret,
        issuer_host_id: host.host_id().to_string(),
        issuer_display_name: "Compat Desktop".into(),
        issuer_fp: host.cert_sha256().to_string(),
        endpoints: vec!["100.64.0.42:41234".into()],
        relay_url: Some("wss://relay.example.com/ws".into()),
        expires_at_ms: 1_900_000_000_000,
        summary: PairingV2Summary::from_draft(&draft),
        grant_digest: draft.digest_hex(),
    };

    let code_v2 = encode_pairing_v2_code(&payload_v2).expect("encode sbpair2");
    assert!(code_v2.starts_with("sbpair2:"));
    assert_eq!(
        decode_pairing_v2_code(&code_v2).expect("decode sbpair2"),
        payload_v2
    );

    let legacy_v2 = format!(
        "wbpair2:{}",
        code_v2.strip_prefix("sbpair2:").expect("sbpair2 prefix")
    );
    assert_eq!(
        decode_pairing_v2_code(&legacy_v2).expect("decode legacy wbpair2"),
        payload_v2
    );

    let payload_v1 = PairingPayload {
        version: PAIRING_CODE_VERSION,
        host_id: host.host_id().to_string(),
        display_name: "Compat Desktop".into(),
        cert_sha256: host.cert_sha256().to_string(),
        endpoints: vec!["100.64.0.42:41234".into()],
        relay_url: None,
        expires_at_ms: 1_900_000_000_000,
        nonce: "a".repeat(64),
    };
    let code_v1 = encode_pairing_code(&payload_v1).expect("encode sbpair1");
    assert!(code_v1.starts_with("sbpair1:"));
    assert_eq!(
        decode_pairing_code(&code_v1).expect("decode sbpair1"),
        payload_v1
    );
    let legacy_v1 = format!(
        "wbpair1:{}",
        code_v1.strip_prefix("sbpair1:").expect("sbpair1 prefix")
    );
    assert_eq!(
        decode_pairing_code(&legacy_v1).expect("decode legacy wbpair1"),
        payload_v1
    );
}

#[test]
fn wo_130_sbpair2_remote_enrollment_over_tls_and_mtls_followup() {
    use std::sync::Arc;
    use workbench_core::peer::{
        LivePeerTrustStore, PAIRING_V2_VERSION, PairingV2Payload, PairingV2Summary,
        PeerInviteRedeemRequest, PeerMtlsConnector, RelayTlsConfig, TrustedPeer,
        redeem_peer_invite_over_tls,
    };

    let dir = temp_test_dir("wo130-enrollment");
    let (server, server_id, server_addr) = spawn_peer_node(&dir, "desktop-host");
    let _proj_id = open_and_share_workspace(&server, &dir.join("mobile-ws"), "sws-mobile-1");

    let mobile_identity = HostIdentity::generate_ephemeral().expect("mobile identity");
    let draft = make_draft(
        &["sws-mobile-1"],
        HarnessKind::Codex,
        &["gpt-5.4"],
        PeerCapabilities::read_only(),
    );

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio test rt");

    // 1. Before any invite is issued, sb-pair/1 must be rejected at TLS ALPN gate.
    let server_summary = server.host_identity_summary().expect("host identity summary");
    let bogus_invite = PairingV2Payload {
        version: PAIRING_V2_VERSION,
        invite_id: "inv-none".into(),
        secret: generate_pairing_v2_secret_hex().expect("secret"),
        issuer_host_id: server_id.clone(),
        issuer_display_name: "Desktop".into(),
        issuer_fp: server_summary.cert_sha256.clone(),
        endpoints: vec![server_addr.to_string()],
        relay_url: None,
        expires_at_ms: unix_epoch_ms() + 120_000,
        summary: PairingV2Summary::from_draft(&draft),
        grant_digest: draft.digest_hex(),
    };
    let rejected_no_invite = rt.block_on(redeem_peer_invite_over_tls(
        &mobile_identity,
        &bogus_invite,
        "iPhone 16 Pro",
        &RelayTlsConfig::SystemRoots,
    ));
    assert!(
        rejected_no_invite.is_err(),
        "sb-pair/1 must close connection when no active invite exists"
    );

    // 2. Issue two active sbpair2: invites: inv_1 for redemption, inv_2 kept active so replay of
    //    inv_1 reaches the transactional redeem handler and returns `invite_already_redeemed`.
    server
        .try_send(UiCommand::GeneratePermissionedPairingCode {
            draft: draft.clone(),
            ttl_ms: Some(120_000),
        })
        .unwrap();
    let (inv_1_id, inv_1_code, inv_1_digest) =
        recv_matching(&server, Duration::from_secs(5), |ev| match ev {
            CoreEvent::PermissionedPairingCodeGenerated {
                invite_id,
                code,
                grant_digest,
                ..
            } => Some((invite_id, code, grant_digest)),
            _ => None,
        });
    assert!(inv_1_code.starts_with(PAIRING_V2_PREFIX));
    let mut decoded_inv_1 = decode_pairing_v2_code(&inv_1_code).expect("decode inv_1");
    decoded_inv_1.endpoints = vec![server_addr.to_string()];

    server
        .try_send(UiCommand::GeneratePermissionedPairingCode {
            draft: draft.clone(),
            ttl_ms: Some(120_000),
        })
        .unwrap();
    let inv_2_id = recv_matching(&server, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PermissionedPairingCodeGenerated { invite_id, .. }
            if invite_id != inv_1_id =>
        {
            Some(invite_id)
        }
        _ => None,
    });

    // 2b. Negative security assertions:
    //     - PeerInviteRedeemRequest rejects any self-reported `peer_host_id` field (`deny_unknown_fields`).
    //     - While active invites exist, an unpaired certificate dialing `workbench-peer/1` MUST be
    //       rejected and MUST NEVER downgrade to `sb-pair/1`.
    let forged_req = serde_json::from_value::<PeerInviteRedeemRequest>(json!({
        "invite_id": inv_1_id,
        "secret_b64": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        "peer_display_name": "Forged Phone",
        "peer_host_id": "wb-0123456789abcdef",
    }));
    assert!(
        forged_req.is_err(),
        "PeerInviteRedeemRequest must reject unknown/self-reported peer_host_id field"
    );

    let unpaired_trust = LivePeerTrustStore::new();
    unpaired_trust
        .upsert_active_peer(TrustedPeer {
            host_id: decoded_inv_1.issuer_host_id.clone(),
            display_name: decoded_inv_1.issuer_display_name.clone(),
            cert_sha256: decoded_inv_1.issuer_fp.clone(),
        })
        .expect("pin desktop host in unpaired trust store");
    let unpaired_connector =
        PeerMtlsConnector::new(mobile_identity.clone(), Arc::new(unpaired_trust));
    let rejected_mtls = rt.block_on(async {
        match PeerRpcClient::connect_tcp(
            &unpaired_connector,
            &decoded_inv_1.issuer_host_id,
            &server_addr.to_string(),
        )
        .await
        {
            Err(_) => Ok(()),
            Ok(client) => {
                // TLS 1.3 clients return from handshake after sending ClientFinished; the
                // server's post-handshake fatal alert surfaces on the first RPC frame exchange.
                match client.list_shared_workspaces().await {
                    Err(_) => Ok(()),
                    Ok(resp) => Err(format!(
                        "unpaired client unexpectedly succeeded on workbench-peer/1: {resp:?}"
                    )),
                }
            }
        }
    });
    assert!(
        rejected_mtls.is_ok(),
        "unpaired certificate over workbench-peer/1 must be rejected even when active invites exist: {:?}",
        rejected_mtls.err()
    );

    // 3. First-time enrollment over sb-pair/1 succeeds for unpaired mobile device.
    let redeem_ok = rt
        .block_on(redeem_peer_invite_over_tls(
            &mobile_identity,
            &decoded_inv_1,
            "iPhone 16 Pro",
            &RelayTlsConfig::SystemRoots,
        ))
        .expect("first-time sb-pair/1 enrollment succeeds");
    assert!(redeem_ok.ok, "expected ok=true, got {redeem_ok:?}");
    assert_eq!(redeem_ok.invite_id.as_deref(), Some(inv_1_id.as_str()));
    assert_eq!(
        redeem_ok.peer_host_id.as_deref(),
        Some(mobile_identity.host_id())
    );
    assert_eq!(
        redeem_ok.peer_cert_fp.as_deref(),
        Some(mobile_identity.cert_sha256())
    );
    assert_eq!(redeem_ok.grant_version, Some(1));
    assert_eq!(redeem_ok.grant_digest.as_deref(), Some(inv_1_digest.as_str()));
    assert_eq!(redeem_ok.issuer_host_id.as_deref(), Some(server_id.as_str()));

    // Verify Core emitted PeerPaired with empty reverse endpoints (mobile is dial-out only).
    let paired_record = recv_matching(&server, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerPaired { peer, .. } if peer.host_id == mobile_identity.host_id() => {
            Some(peer)
        }
        _ => None,
    });
    assert!(paired_record.endpoints.is_empty());
    assert!(paired_record.relay_url.is_none());

    // 4. Replaying the exact same invite is rejected with `invite_already_redeemed`.
    let replay_resp = rt
        .block_on(redeem_peer_invite_over_tls(
            &mobile_identity,
            &decoded_inv_1,
            "iPhone 16 Pro",
            &RelayTlsConfig::SystemRoots,
        ))
        .expect("replay request returns structured error response");
    assert!(!replay_resp.ok);
    assert_eq!(
        replay_resp.error_code.as_deref(),
        Some("invite_already_redeemed")
    );

    // Cancel inv_2 so zero active invites remain.
    server
        .try_send(UiCommand::CancelPeerInvite {
            invite_id: inv_2_id.clone(),
        })
        .unwrap();
    let _ = recv_matching(&server, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerInviteCancelled { invite_id, .. } if invite_id == inv_2_id => Some(()),
        _ => None,
    });

    // 5. Immediately connect over everyday `workbench-peer/1` mTLS using the exact same mobile
    //    certificate and call METHOD_LIST_SHARED_WORKSPACES successfully.
    let mobile_trust = LivePeerTrustStore::new();
    mobile_trust
        .upsert_active_peer(TrustedPeer {
            host_id: decoded_inv_1.issuer_host_id.clone(),
            display_name: decoded_inv_1.issuer_display_name.clone(),
            cert_sha256: decoded_inv_1.issuer_fp.clone(),
        })
        .expect("pin desktop host in mobile trust store");
    let connector = PeerMtlsConnector::new(mobile_identity.clone(), Arc::new(mobile_trust));

    let shared_resp = rt.block_on(async {
        let client = PeerRpcClient::connect_tcp(
            &connector,
            &decoded_inv_1.issuer_host_id,
            &server_addr.to_string(),
        )
        .await
        .expect("everyday workbench-peer/1 mTLS connect succeeds after enrollment");
        client
            .list_shared_workspaces()
            .await
            .expect("METHOD_LIST_SHARED_WORKSPACES succeeds")
    });
    assert_eq!(shared_resp.host_id, server_id);
    assert_eq!(shared_resp.workspaces.len(), 1);
    assert_eq!(
        shared_resp.workspaces[0].shared_workspace_id,
        "sws-mobile-1"
    );

    server.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}
