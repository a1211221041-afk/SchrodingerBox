use super::super::*;
use super::wait_event;
use crate::model::{
    BiliActionKind, BiliConfig, BiliRouteState, BiliRunMode, BiliServiceStatus, WorkbenchStore,
};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize};

fn spawn_mock_bili_http_server(
    data_dir: PathBuf,
    fail_plugin_status: Arc<AtomicBool>,
) -> (u16, Arc<AtomicBool>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock bili server");
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let data_dir_str = data_dir.to_string_lossy().into_owned();

    let handle = thread::spawn(move || {
        while !stop_flag.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let target = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_ascii_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, body) = if target == "/__bili/health" {
                        (
                            "200 OK",
                            serde_json::json!({
                                "ok": true,
                                "version": "0.5.0",
                                "pid": 9999
                            })
                            .to_string(),
                        )
                    } else if target == "/__bili/status" {
                        (
                            "200 OK",
                            serde_json::json!({
                                "storage": { "degraded": false, "ingestFailures": 0 },
                                "dataDir": data_dir_str,
                            })
                            .to_string(),
                        )
                    } else if target.starts_with("/__bili/plugin/status?conversationId=") {
                        if fail_plugin_status.load(Ordering::Acquire) {
                            ("500 Internal Server Error", r#"{"ok":false}"#.to_string())
                        } else {
                            (
                                "200 OK",
                                serde_json::json!({
                                    "ok": true,
                                    "phase": "active",
                                    "stats": {
                                        "tokensBefore": 200000,
                                        "tokensAfter": 80000,
                                        "foldedRanges": 5,
                                        "prefixCacheHitRate": 0.915
                                    }
                                })
                                .to_string(),
                            )
                        }
                    } else {
                        ("404 Not Found", "{}".to_string())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}"
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    (port, stop, handle)
}

fn make_mock_codex_factory(spawns: Arc<AtomicUsize>) -> CodexClientFactory {
    Arc::new(move || {
        spawns.fetch_add(1, Ordering::SeqCst);
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            loop {
                line.clear();
                if br.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let msg: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                let method = msg["method"].as_str().unwrap_or("");
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": {
                                "userAgent": "mock-codex/0.177.0",
                                "codexHome": "/tmp/codex",
                                "platformFamily": "unix",
                                "platformOs": "linux"
                            }
                        }),
                    ),
                    "model/list" => send(
                        &mut w,
                        serde_json::json!({
                            "id": id.unwrap(),
                            "result": { "data": [], "nextCursor": null }
                        }),
                    ),
                    _ => {}
                }
            }
        });
        Ok(CodexClient::from_io(s2c_read, c2s_write, None))
    })
}

#[test]
fn bili_config_change_marks_needs_engine_restart_without_killing_and_clears_after_reclaim() {
    let root = std::env::temp_dir().join(format!(
        "wb-bili-fingerprint-e2e-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let ca_dir = root.join("ca");
    std::fs::create_dir_all(&ca_dir).unwrap();
    let combined_ca = ca_dir.join("combined-ca.pem");
    std::fs::write(
        &combined_ca,
        "-----BEGIN CERTIFICATE-----\nTEST\n-----END CERTIFICATE-----\n",
    )
    .unwrap();

    let fail_plugin = Arc::new(AtomicBool::new(false));
    let (port, stop_srv, srv_handle) = spawn_mock_bili_http_server(root.clone(), fail_plugin);

    let spawns = Arc::new(AtomicUsize::new(0));
    let codex_factory = make_mock_codex_factory(Arc::clone(&spawns));
    let handle = CoreRuntime::spawn_in_memory_with_factories(
        CoreRuntimeConfig::default().with_control_pipe(false),
        Some(codex_factory),
        None,
    );
    let mut guard = EventSeqGuard::new();
    let mut store = WorkbenchStore::empty_state();

    // 1. Lazily start Codex while bili is disabled (spawn fingerprint == inactive).
    handle
        .try_send(UiCommand::RefreshModels {
            harness: HarnessKind::Codex,
        })
        .unwrap();
    loop {
        let ev = wait_event(&handle, &mut guard);
        if matches!(
            ev.event,
            CoreEvent::ModelsLoaded {
                harness: HarnessKind::Codex,
                ..
            }
        ) {
            break;
        }
    }
    assert_eq!(spawns.load(Ordering::SeqCst), 1);
    assert!(!store.bili_harness_needs_restart(HarnessKind::Codex));

    // 2. Enable bili External mode + Codex opt-in. Running Codex MUST NOT be killed,
    //    and once the async probe discovers Running + combined-ca.pem, needs_restart[Codex] == true.
    let mut cfg = BiliConfig::default();
    cfg.enabled = true;
    cfg.mode = BiliRunMode::External {
        endpoint: format!("http://127.0.0.1:{port}"),
    };
    cfg.set_harness_enabled(HarnessKind::Codex, true);
    handle.try_send(UiCommand::SetBiliConfig { config: cfg }).unwrap();

    let mut saw_running_needs_restart = false;
    for _ in 0..16 {
        let ev = wait_event(&handle, &mut guard);
        if let CoreEvent::BiliServiceStatusUpdated(snap) = ev.event {
            store.apply_bili_service_status_updated(snap);
            if matches!(
                store.bili_service_status(),
                BiliServiceStatus::Running { port: p, .. } if *p == port
            ) && store.bili_harness_needs_restart(HarnessKind::Codex)
            {
                saw_running_needs_restart = true;
                break;
            }
        }
    }
    assert!(
        saw_running_needs_restart,
        "expected running Codex to be flagged needs_engine_restart after enabling bili Codex MITM"
    );
    assert!(!store.bili_harness_needs_restart(HarnessKind::Pi));
    assert!(!store.bili_harness_needs_restart(HarnessKind::Agy));
    assert_eq!(store.bili_runtime.codex_combined_ca_path, Some(combined_ca));
    assert_eq!(
        store.bili_runtime.dashboard_url.as_deref(),
        Some(format!("http://127.0.0.1:{port}/__bili/").as_str())
    );

    // 3. Reclaim idle Codex via existing `UiCommand::ReclaimIdleProcess`: clears needs_restart!
    handle
        .try_send(UiCommand::ReclaimIdleProcess {
            harness: HarnessKind::Codex,
        })
        .unwrap();
    let mut saw_reclaimed = false;
    let mut saw_restart_cleared = false;
    for _ in 0..20 {
        let ev = wait_event(&handle, &mut guard);
        match ev.event {
            CoreEvent::BiliServiceStatusUpdated(snap) => {
                store.apply_bili_service_status_updated(snap);
                if !store.bili_harness_needs_restart(HarnessKind::Codex) {
                    saw_restart_cleared = true;
                }
            }
            CoreEvent::ProcessReclaimUpdated(rep)
                if rep.harness == HarnessKind::Codex && rep.phase == ReclaimPhase::Reclaimed =>
            {
                saw_reclaimed = true;
            }
            _ => {}
        }
        if saw_reclaimed && saw_restart_cleared {
            break;
        }
    }
    assert!(saw_reclaimed, "expected Codex reclaim to complete");
    assert!(
        saw_restart_cleared,
        "expected needs_engine_restart[Codex] to clear after ReclaimIdleProcess"
    );

    handle.shutdown();
    stop_srv.store(true, Ordering::Release);
    let _ = srv_handle.join();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn bili_session_offload_refresh_and_test_endpoint_preserve_honest_store_state() {
    let root = std::env::temp_dir().join(format!(
        "wb-bili-session-e2e-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    std::fs::create_dir_all(&root).unwrap();

    let fail_plugin = Arc::new(AtomicBool::new(false));
    let (port, stop_srv, srv_handle) =
        spawn_mock_bili_http_server(root.clone(), Arc::clone(&fail_plugin));

    let handle = CoreRuntime::spawn_in_memory(
        CoreRuntimeConfig::default().with_control_pipe(false),
    );
    let mut guard = EventSeqGuard::new();
    let mut store = WorkbenchStore::empty_state();

    // 1. TestBiliEndpoint succeeds without mutating config.
    let ep = format!("http://127.0.0.1:{port}");
    handle
        .try_send(UiCommand::TestBiliEndpoint {
            endpoint: ep.clone(),
        })
        .unwrap();
    let fb = loop {
        let ev = wait_event(&handle, &mut guard);
        if let CoreEvent::BiliActionFeedback(fb) = ev.event {
            break fb;
        }
    };
    assert_eq!(fb.action, BiliActionKind::TestEndpoint);
    assert!(fb.ok);
    assert!(!store.bili_config().enabled);

    // 2. Configure bili External mode and wait for Running status.
    let mut cfg = BiliConfig::default();
    cfg.enabled = true;
    cfg.mode = BiliRunMode::External { endpoint: ep };
    handle.try_send(UiCommand::SetBiliConfig { config: cfg }).unwrap();
    loop {
        let ev = wait_event(&handle, &mut guard);
        if let CoreEvent::BiliServiceStatusUpdated(snap) = ev.event {
            store.apply_bili_service_status_updated(snap);
            if store.bili_service_status().is_running() {
                break;
            }
        }
    }

    // 3. Create workspace + thread without native_session_id -> RefreshBiliSessionOffload reports honest None.
    handle
        .try_send(UiCommand::OpenWorkspace {
            path: root.to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_id = loop {
        let ev = wait_event(&handle, &mut guard);
        if let CoreEvent::WorkspaceOpened { project, .. } = ev.event {
            break project.id;
        }
    };
    handle
        .try_send(UiCommand::CreateThread {
            workspace_id: ws_id.clone(),
            title: "No Native Yet".into(),
            harness: HarnessKind::Pi,
            model_id: None,
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    let tid_empty = loop {
        let ev = wait_event(&handle, &mut guard);
        if let CoreEvent::ThreadCreated { thread, .. } = ev.event {
            break thread.id;
        }
    };
    handle
        .try_send(UiCommand::RefreshBiliSessionOffload {
            thread_id: tid_empty.clone(),
        })
        .unwrap();
    loop {
        let ev = wait_event(&handle, &mut guard);
        if let CoreEvent::BiliSessionOffloadUpdated {
            thread_id,
            offload,
            refreshing,
            error,
        } = ev.event
            && thread_id == tid_empty
            && !refreshing
        {
            store.apply_bili_session_offload_updated(&thread_id, offload, refreshing, error);
            break;
        }
    }
    let empty_obs = store.bili_session_offload_for(&tid_empty).unwrap();
    assert_eq!(empty_obs.route, None);
    assert_eq!(empty_obs.stats, None);

    // 4. Thread WITH native_session_id fetches real stats, and a subsequent HTTP 500 preserves prior stats.
    handle
        .try_send(UiCommand::CreateThread {
            workspace_id: ws_id,
            title: "With Native".into(),
            harness: HarnessKind::Pi,
            model_id: None,
            thinking_level: None,
            native_session_id: Some("pi-native-42".into()),
        })
        .unwrap();
    let tid_live = loop {
        let ev = wait_event(&handle, &mut guard);
        if let CoreEvent::ThreadCreated { thread, .. } = ev.event {
            break thread.id;
        }
    };
    handle
        .try_send(UiCommand::RefreshBiliSessionOffload {
            thread_id: tid_live.clone(),
        })
        .unwrap();
    loop {
        let ev = wait_event(&handle, &mut guard);
        if let CoreEvent::BiliSessionOffloadUpdated {
            thread_id,
            offload,
            refreshing,
            error,
        } = ev.event
            && thread_id == tid_live
        {
            store.apply_bili_session_offload_updated(&thread_id, offload, refreshing, error);
            if !refreshing {
                break;
            }
        }
    }
    let obs = store.bili_session_offload_for(&tid_live).unwrap();
    assert_eq!(obs.route, Some(BiliRouteState::Routed));
    let stats = obs.stats.as_ref().unwrap();
    assert_eq!(stats.tokens_before, Some(200_000));
    assert_eq!(stats.tokens_after, Some(80_000));
    assert_eq!(stats.folded_ranges, Some(5));
    assert_eq!(stats.prefix_cache_hit_permille, Some(915));
    assert_eq!(stats.saved_permille_signed(), Some(600));
    assert_eq!(store.bili_session_error_for(&tid_live), None);

    // Trigger HTTP 500 on next refresh: store MUST preserve previous snapshot and record error.
    fail_plugin.store(true, Ordering::Release);
    handle
        .try_send(UiCommand::RefreshBiliSessionOffload {
            thread_id: tid_live.clone(),
        })
        .unwrap();
    loop {
        let ev = wait_event(&handle, &mut guard);
        if let CoreEvent::BiliSessionOffloadUpdated {
            thread_id,
            offload,
            refreshing,
            error,
        } = ev.event
            && thread_id == tid_live
        {
            store.apply_bili_session_offload_updated(&thread_id, offload, refreshing, error);
            if !refreshing {
                break;
            }
        }
    }
    let preserved = store.bili_session_offload_for(&tid_live).unwrap();
    assert_eq!(
        preserved.stats.as_ref().and_then(|s| s.tokens_before),
        Some(200_000)
    );
    assert!(store.bili_session_error_for(&tid_live).is_some());

    handle.shutdown();
    stop_srv.store(true, Ordering::Release);
    let _ = srv_handle.join();
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn three_harness_launch_factories_isolate_bili_env_per_child_process() {
    use crate::harness::bili::{BiliLaunchContext, BiliLaunchInjector};
    use std::os::unix::fs::PermissionsExt;

    let root = std::env::temp_dir().join(format!(
        "wb-bili-factory-iso-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let ca_dir = root.join("ca");
    std::fs::create_dir_all(&ca_dir).unwrap();
    let combined_ca = ca_dir.join("combined-ca.pem");
    std::fs::write(
        &combined_ca,
        "-----BEGIN CERTIFICATE-----\nISO\n-----END CERTIFICATE-----\n",
    )
    .unwrap();

    let make_env_dump_stub = |name: &str, out_file: &Path| -> PathBuf {
        let script_path = root.join(name);
        let script = format!(
            "#!/bin/sh\n\
             printf 'HTTPS_PROXY=%s\\nSSL_CERT_FILE=%s\\nNO_PROXY=%s\\nCLOUD_CODE_URL=%s\\nBILI_PROXY_URL=%s\\n' \
             \"$HTTPS_PROXY\" \"$SSL_CERT_FILE\" \"$NO_PROXY\" \"$CLOUD_CODE_URL\" \"$BILI_PROXY_URL\" > \"{}\"\n\
             sleep 5\n",
            out_file.display()
        );
        std::fs::write(&script_path, script).unwrap();
        let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_path, perms).unwrap();
        script_path
    };

    let read_env_dump = |out_file: &Path| -> BTreeMap<String, String> {
        for _ in 0..80 {
            if let Ok(raw) = std::fs::read_to_string(out_file)
                && raw.contains("BILI_PROXY_URL=")
            {
                let mut map = BTreeMap::new();
                for line in raw.lines() {
                    if let Some((k, v)) = line.split_once('=') {
                        map.insert(k.to_string(), v.to_string());
                    }
                }
                return map;
            }
            thread::sleep(Duration::from_millis(25));
        }
        panic!("timed out waiting for env dump at {}", out_file.display());
    };

    let mut cfg = BiliConfig::default();
    cfg.enabled = true;
    cfg.set_harness_enabled(HarnessKind::Pi, true);
    cfg.set_harness_enabled(HarnessKind::Agy, true);
    cfg.set_harness_enabled(HarnessKind::Codex, true);

    let injector = BiliLaunchInjector::new(BiliLaunchContext {
        config: cfg,
        service_status: BiliServiceStatus::Running {
            port: 18787,
            version: "0.5.0".to_string(),
        },
        pi_plugin_installed: true,
        codex_combined_ca_path: Some(combined_ca.clone()),
    });

    // 1. Codex via `factory_from_mode`
    let codex_out = root.join("codex.env");
    let codex_stub = make_env_dump_stub("stub-codex", &codex_out);
    let codex_factory = factory_from_mode(
        &CoreCodexMode::CustomLaunch(CodexLaunchConfig::for_binary(codex_stub)),
        Some(injector.clone()),
    )
    .unwrap();
    let mut codex_client = codex_factory().expect("spawn stub codex");
    let codex_env = read_env_dump(&codex_out);
    let _ = codex_client.shutdown(Duration::from_secs(2));

    assert_eq!(
        codex_env.get("HTTPS_PROXY").map(String::as_str),
        Some("http://127.0.0.1:18787")
    );
    assert_eq!(
        codex_env.get("SSL_CERT_FILE").map(String::as_str),
        Some(combined_ca.to_string_lossy().as_ref())
    );
    assert!(
        codex_env
            .get("NO_PROXY")
            .is_some_and(|v| v.contains("127.0.0.1") && v.contains("localhost"))
    );
    assert_eq!(codex_env.get("CLOUD_CODE_URL").map(String::as_str), Some(""));
    assert_eq!(codex_env.get("BILI_PROXY_URL").map(String::as_str), Some(""));

    // 2. Pi via `pi_factory_from_mode`
    let pi_out = root.join("pi.env");
    let pi_stub = make_env_dump_stub("stub-pi", &pi_out);
    let pi_factory = pi_factory_from_mode(
        &CorePiMode::CustomLaunch(PiLaunchConfig::for_binary(pi_stub)),
        Some(injector.clone()),
    )
    .unwrap();
    let mut pi_client = pi_factory(&PiSessionLaunchRequest {
        local_thread_id: "t-pi".into(),
        cwd: None,
        session_file: None,
        append_system_prompt: None,
        env: Vec::new(),
    })
    .expect("spawn stub pi");
    let pi_env = read_env_dump(&pi_out);
    let _ = pi_client.shutdown(Duration::from_secs(2));

    assert_eq!(
        pi_env.get("BILI_PROXY_URL").map(String::as_str),
        Some("http://127.0.0.1:18787")
    );
    assert_ne!(
        pi_env.get("HTTPS_PROXY").map(String::as_str),
        Some("http://127.0.0.1:18787")
    );
    assert_ne!(
        pi_env.get("SSL_CERT_FILE").map(String::as_str),
        Some(combined_ca.to_string_lossy().as_ref())
    );
    assert_eq!(pi_env.get("CLOUD_CODE_URL").map(String::as_str), Some(""));

    // 3. agy via `agy_factory_from_mode`
    let agy_out = root.join("agy.env");
    let agy_stub = make_env_dump_stub("stub-agy", &agy_out);
    let agy_factory = agy_factory_from_mode(
        &CoreAgyMode::CustomLaunch(AgyLaunchConfig::for_binary(agy_stub)),
        Some(injector),
    )
    .unwrap();
    let mut agy_client = agy_factory(&AgySessionLaunchRequest {
        local_thread_id: "t-agy".into(),
        cwd: None,
        env: Vec::new(),
        require_skip_permissions: false,
    })
    .expect("spawn stub agy");
    let agy_env = read_env_dump(&agy_out);
    let _ = agy_client.shutdown(Duration::from_secs(2));

    assert!(
        agy_env
            .get("CLOUD_CODE_URL")
            .is_some_and(|v| v.starts_with("http://127.0.0.1:18787/bili/"))
    );
    assert_ne!(
        agy_env.get("HTTPS_PROXY").map(String::as_str),
        Some("http://127.0.0.1:18787")
    );
    assert_ne!(
        agy_env.get("SSL_CERT_FILE").map(String::as_str),
        Some(combined_ca.to_string_lossy().as_ref())
    );
    assert_eq!(agy_env.get("BILI_PROXY_URL").map(String::as_str), Some(""));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn p1_external_to_managed_switch_resets_running_state_and_flags_drift() {
    let root = std::env::temp_dir().join(format!(
        "wb-bili-mode-switch-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let ca_dir = root.join("ca");
    std::fs::create_dir_all(&ca_dir).unwrap();
    let combined_ca = ca_dir.join("combined-ca.pem");
    std::fs::write(
        &combined_ca,
        "-----BEGIN CERTIFICATE-----\nMODE\n-----END CERTIFICATE-----\n",
    )
    .unwrap();

    let fail_plugin = Arc::new(AtomicBool::new(false));
    let (ext_port, stop_srv, srv_handle) = spawn_mock_bili_http_server(root.clone(), fail_plugin);

    let spawns = Arc::new(AtomicUsize::new(0));
    let codex_factory = make_mock_codex_factory(Arc::clone(&spawns));
    let handle = CoreRuntime::spawn_in_memory_with_factories(
        CoreRuntimeConfig::default().with_control_pipe(false),
        Some(codex_factory),
        None,
    );
    let mut guard = EventSeqGuard::new();
    let mut store = WorkbenchStore::empty_state();

    // 1. Enable External mode pointing at mock server + Codex opt-in; wait until Running.
    let mut ext_cfg = BiliConfig::default();
    ext_cfg.enabled = true;
    ext_cfg.mode = BiliRunMode::External {
        endpoint: format!("http://127.0.0.1:{ext_port}"),
    };
    ext_cfg.set_harness_enabled(HarnessKind::Codex, true);
    handle
        .try_send(UiCommand::SetBiliConfig { config: ext_cfg })
        .unwrap();
    loop {
        let ev = wait_event(&handle, &mut guard);
        if let CoreEvent::BiliServiceStatusUpdated(snap) = ev.event {
            store.apply_bili_service_status_updated(snap);
            if matches!(
                store.bili_service_status(),
                BiliServiceStatus::Running { port, .. } if *port == ext_port
            ) {
                break;
            }
        }
    }

    // 2. Spawn Codex while External is Running -> spawned fingerprint captures ext_port.
    handle
        .try_send(UiCommand::RefreshModels {
            harness: HarnessKind::Codex,
        })
        .unwrap();
    loop {
        let ev = wait_event(&handle, &mut guard);
        if matches!(
            ev.event,
            CoreEvent::ModelsLoaded {
                harness: HarnessKind::Codex,
                ..
            }
        ) {
            break;
        }
    }
    assert!(!store.bili_harness_needs_restart(HarnessKind::Codex));

    // 3. Switch External -> Managed (even using the SAME port number ext_port!).
    //    Core MUST reset stale External Running status to Stopped and flag Codex as needing restart.
    let mut managed_cfg = BiliConfig::default();
    managed_cfg.enabled = true;
    managed_cfg.mode = BiliRunMode::Managed;
    managed_cfg.managed_port = ext_port;
    managed_cfg.set_harness_enabled(HarnessKind::Codex, true);
    handle
        .try_send(UiCommand::SetBiliConfig {
            config: managed_cfg,
        })
        .unwrap();
    loop {
        let ev = wait_event(&handle, &mut guard);
        if let CoreEvent::BiliServiceStatusUpdated(snap) = ev.event {
            store.apply_bili_service_status_updated(snap);
            if store.bili_config().mode == BiliRunMode::Managed {
                break;
            }
        }
    }
    assert_eq!(
        store.bili_service_status(),
        &BiliServiceStatus::Stopped,
        "switching External -> Managed must never inherit old External Running status"
    );
    assert_eq!(store.bili_runtime.dashboard_url, None);
    assert!(
        store.bili_harness_needs_restart(HarnessKind::Codex),
        "Codex launched under External must be flagged needs_engine_restart after switching to Managed"
    );
    assert!(
        !store
            .bili_runtime
            .target_fingerprints
            .get(&HarnessKind::Codex)
            .unwrap()
            .is_active(),
        "stopped Managed mode must never advertise active target injection from old External port"
    );

    handle.shutdown();
    stop_srv.store(true, Ordering::Release);
    let _ = srv_handle.join();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn p1_managed_port_change_while_managed_running_flags_needs_engine_restart_e2e() {
    let root = std::env::temp_dir().join(format!(
        "wb-bili-managed-port-drift-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let ca_dir = root.join("ca");
    std::fs::create_dir_all(&ca_dir).unwrap();
    let combined_ca = ca_dir.join("combined-ca.pem");
    std::fs::write(
        &combined_ca,
        "-----BEGIN CERTIFICATE-----\nPORT\n-----END CERTIFICATE-----\n",
    )
    .unwrap();

    // Build an in-memory CoreWorker directly to simulate Managed Running on 18787 with a live
    // Codex client spawned on 18787, then update managed_port -> 18900 via handle_set_bili_config.
    let db = WorkbenchDb::open_in_memory().unwrap();
    let (async_tx, _async_rx) = flume::bounded::<WorkerAsyncResult>(16);
    let (ctrl_tx, _ctrl_rx) = flume::bounded::<ControlCall>(4);
    let subscriptions = EventSubscriptionRegistry::<SequencedEvent>::new();
    let sub = subscriptions.subscribe(32);

    let mut initial_cfg = BiliConfig::default();
    initial_cfg.enabled = true;
    initial_cfg.mode = BiliRunMode::Managed;
    initial_cfg.managed_port = 18787;
    initial_cfg.set_harness_enabled(HarnessKind::Codex, true);

    let mut bili_manager = BiliManager::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let fake_bili = root.join("fake-bili");
        std::fs::write(&fake_bili, "#!/bin/sh\nsleep 30\n").unwrap();
        let mut perms = std::fs::metadata(&fake_bili).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_bili, perms).unwrap();
        initial_cfg.binary_override = Some(fake_bili);
        bili_manager.start_managed(&initial_cfg).unwrap();
        assert_eq!(bili_manager.managed_port(), Some(18787));
    }

    let (c2s_read, c2s_write) = std::io::pipe().unwrap();
    let (s2c_read, s2c_write) = std::io::pipe().unwrap();
    drop(c2s_read);
    let codex_client = CodexClient::from_io(s2c_read, c2s_write, None);

    let mut worker = CoreWorker {
        db,
        seq_gen: SeqGenerator::new(),
        subscriptions,
        shared: Arc::new(SharedChannelState::default()),
        async_result_tx: async_tx,
        async_result_rx: None,
        pending_turn_launches: PendingTurnLaunchGuard::new(),
        codex_dispatch_workers: Vec::new(),
        codex_factory: None,
        codex_client: Some(codex_client),
        codex_catalog: Vec::new(),
        pi_factory: None,
        agy_factory: None,
        agy_native_home: None,
        codex_mode: CoreCodexMode::Disabled,
        pi_mode: CorePiMode::Disabled,
        agy_quota_mode: CoreAgyMode::Disabled,
        btw_tasks: HashMap::new(),
        btw_finished_workers: Vec::new(),
        agy_quota: None,
        agy_quota_in_flight: false,
        agy_quota_worker: None,
        agy_quota_done_rx: None,
        agy_quota_last_fetched_at: None,
        agy_quota_failure_count: 0,
        price_catalog: Arc::new(ModelPriceCatalog::load_default()),
        agy_usage_generations: HashMap::new(),
        agy_usage_in_flight: HashSet::new(),
        agy_usage_queued: HashMap::new(),
        codex_last_billed_totals: HashMap::new(),
        agy_native_reader: Arc::new(FsAgyNativeStateReader::new(None)),
        agy_idle_reclaim_timeout: None,
        agy_wake_poll_interval: Duration::from_secs(1),
        agy_wake_expect_timeout: Duration::from_secs(1),
        agy_clients: HashMap::new(),
        agy_session_ids: HashMap::new(),
        agy_config_options: HashMap::new(),
        agy_available_models: HashMap::new(),
        agy_prompt_image_support: HashMap::new(),
        agy_current_modes: HashMap::new(),
        agy_pending_mode_restore: HashMap::new(),
        active_agy_turns: HashMap::new(),
        agy_inflight_tools_by_wire_id: HashMap::new(),
        agy_aborted_prompt_ids: HashMap::new(),
        pending_agy_interactions: HashMap::new(),
        agy_lifecycles: HashMap::new(),
        agy_last_activity_at: HashMap::new(),
        agy_auto_reclaim_blocked_kinds: HashMap::new(),
        agy_reclaim_done_rxs: HashMap::new(),
        agy_reclaim_workers: HashMap::new(),
        last_agy_resume_latency_ms: None,
        last_agy_resumed_session_id: None,
        agy_background_trackers: HashMap::new(),
        agy_wake_observers: HashMap::new(),
        agy_last_emitted_bg_status: HashMap::new(),
        pi_idle_reclaim_timeout: None,
        pi_clients: HashMap::new(),
        pi_catalog: Vec::new(),
        pi_thinking_levels: Vec::new(),
        active_pi_turns: HashMap::new(),
        next_pi_turn_token: 0,
        pi_aborted_turn_tokens: HashMap::new(),
        pi_compacting_threads: HashSet::new(),
        pi_lifecycles: HashMap::new(),
        pi_last_activity_at: HashMap::new(),
        pi_auto_reclaim_blocked_kinds: HashMap::new(),
        pi_reclaim_done_rxs: HashMap::new(),
        pi_reclaim_workers: HashMap::new(),
        last_pi_resume_latency_ms: None,
        last_pi_resumed_session_id: None,
        pending_pi_interactions: HashMap::new(),
        codex_lifecycle: ProcessLifecycleQueue::new(),
        codex_hosted_threads: HashSet::new(),
        compacting_threads: HashSet::new(),
        interrupting_turns: HashMap::new(),
        active_background_tasks: HashMap::new(),
        reclaim_done_rx: None,
        reclaim_worker: None,
        last_resume_latency_ms: None,
        last_resumed_session_id: None,
        native_to_local_thread: HashMap::new(),
        attached_native_threads: HashSet::new(),
        active_turns: HashMap::new(),
        cancelled_codex_turns: HashMap::new(),
        codex_cancelled_unconfirmed_launches: HashMap::new(),
        pending_server_requests: HashMap::new(),
        pending_disconnect_checks: HashMap::new(),
        pending_disconnect_retries: HashMap::new(),
        last_completed_turn_ids: HashMap::new(),
        memory_sampler: ProcessTreeSampler::new(),
        last_memory_sample_at: Instant::now(),
        notice_seq: 0,
        control_pipe_name: None,
        session_credentials: SessionCredentialRegistry::new(),
        active_delegations_by_child: HashMap::new(),
        in_flight_watch_wakes: HashMap::new(),
        watchdog: Watchdog::from_runtime(
            &CoreRuntimeConfig::default().with_child_stall_check_timeout(None),
        ),
        child_turn_last_activity_at: HashMap::new(),
        host_identity: HostIdentity::generate_ephemeral().unwrap(),
        pairing_nonces: PairingNonceRegistry::new(),
        peer_trust_store: LivePeerTrustStore::new(),
        peer_shared: Arc::new(PeerRuntimeShared::new()),
        peer_net: Arc::new(PeerNetworkRuntime::new()),
        peer_control_client: ControlClient::new(ctrl_tx),
        remote_views: RemoteHostViewManager::new(),
        active_remote_stream: None,
        remote_stream_gen: 0,
        remote_watch_subscribers: HashMap::new(),
        peer_relay_url: None,
        peer_relay_tls: RelayTlsConfig::SystemRoots,
        peer_disable_direct_for_test: false,
        next_local_import_batch_id: 0,
        active_local_imports: HashMap::new(),
        local_session_cancel: Arc::new(AtomicBool::new(false)),
        local_session_workers: Vec::new(),
        bili_config: initial_cfg.clone(),
        bili_manager,
        bili_injector: BiliLaunchInjector::default(),
        bili_service_status: BiliServiceStatus::Running {
            port: 18787,
            version: "0.5.0".to_string(),
        },
        bili_discovered_binary: None,
        bili_pi_plugin: BiliPiPluginStatus::default(),
        bili_codex_ca_path: Some(combined_ca.clone()),
        bili_codex_ca_missing_reason: None,
        bili_harness_needs_restart: BTreeMap::from([
            (HarnessKind::Codex, false),
            (HarnessKind::Pi, false),
            (HarnessKind::Agy, false),
        ]),
        bili_last_checked_at: None,
        bili_last_error: None,
        bili_probe_generation: 0,
        bili_session_in_flight: HashSet::new(),
        bili_cancel: Arc::new(AtomicBool::new(false)),
        bili_workers: Vec::new(),
        codex_bili_fingerprint: None,
        pi_bili_fingerprints: HashMap::new(),
        agy_bili_fingerprints: HashMap::new(),
    };

    // Record Codex spawned while Managed bili was Running on 18787.
    worker.record_codex_bili_spawn_fingerprint();
    assert_eq!(
        worker.codex_bili_fingerprint.as_ref().and_then(|f| f.port),
        Some(18787)
    );
    assert_eq!(
        worker.bili_harness_needs_restart.get(&HarnessKind::Codex),
        Some(&false)
    );

    // Change target managed_port to 18900 while live managed child is STILL Running on 18787!
    let mut changed_cfg = initial_cfg;
    changed_cfg.managed_port = 18900;
    worker.handle_set_bili_config(changed_cfg);

    #[cfg(unix)]
    assert_eq!(
        worker.bili_service_status,
        BiliServiceStatus::Running {
            port: 18787,
            version: "0.5.0".to_string()
        },
        "actual running status must still truthfully report live managed child on 18787"
    );
    assert_eq!(
        worker.bili_harness_needs_restart.get(&HarnessKind::Codex),
        Some(&true),
        "changing target managed_port while Managed service runs on old port MUST flag needs_engine_restart"
    );
    assert!(
        !worker
            .bili_injector
            .target_fingerprint(HarnessKind::Codex)
            .is_active(),
        "new Codex launches must not receive stale port 18787 once target port changed to 18900"
    );

    // Verify broadcast event also carries needs_restart[Codex] = true.
    let mut saw_event = false;
    while let Some(SubscriberFrame::Event(ev)) = sub.try_recv() {
        if let CoreEvent::BiliServiceStatusUpdated(snap) = ev.event {
            assert_eq!(snap.harness_needs_restart.get(&HarnessKind::Codex), Some(&true));
            saw_event = true;
        }
    }
    assert!(saw_event, "expected BiliServiceStatusUpdated broadcast");

    worker.shutdown_bili();
    drop(s2c_write);
    worker.shutdown_codex();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn p1_non_loopback_external_endpoint_rejected_by_core_runtime_commands() {
    let handle =
        CoreRuntime::spawn_in_memory(CoreRuntimeConfig::default().with_control_pipe(false));
    let mut guard = EventSeqGuard::new();

    // 1. TestBiliEndpoint rejects remote host cleanly with loopback policy error.
    handle
        .try_send(UiCommand::TestBiliEndpoint {
            endpoint: "http://192.168.1.50:8787".to_string(),
        })
        .unwrap();
    let fb = loop {
        let ev = wait_event(&handle, &mut guard);
        if let CoreEvent::BiliActionFeedback(fb) = ev.event {
            break fb;
        }
    };
    assert_eq!(fb.action, BiliActionKind::TestEndpoint);
    assert!(!fb.ok);
    assert!(fb.message.contains("回环"));

    // 2. SetBiliConfig with remote External endpoint reports Unreachable and keeps all target
    //    fingerprints inactive (zero env injection).
    let mut cfg = BiliConfig::default();
    cfg.enabled = true;
    cfg.mode = BiliRunMode::External {
        endpoint: "http://evil.example:8787".to_string(),
    };
    cfg.set_harness_enabled(HarnessKind::Pi, true);
    cfg.set_harness_enabled(HarnessKind::Agy, true);
    cfg.set_harness_enabled(HarnessKind::Codex, true);
    handle
        .try_send(UiCommand::SetBiliConfig { config: cfg })
        .unwrap();
    let snap = loop {
        let ev = wait_event(&handle, &mut guard);
        if let CoreEvent::BiliServiceStatusUpdated(snap) = ev.event {
            break snap;
        }
    };
    assert!(matches!(
        snap.service_status,
        BiliServiceStatus::Unreachable(ref msg) if msg.contains("回环")
    ));
    for h in [HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy] {
        assert!(!snap.target_fingerprints.get(&h).unwrap().is_active());
    }

    handle.shutdown();
}
