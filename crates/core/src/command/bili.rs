//! `CoreWorker` orchestration for `billion-context` (`bili`) configuration, managed process
//! lifecycle, on-demand loopback health/session probes, and per-engine fingerprint drift detection
//! (`WO-022`).
//!
//! Strictly enforces:
//! - Red Line #1: never mutates process-global proxy env vars; only updates `BiliLaunchInjector`.
//! - Red Line #2: Codex `SSL_CERT_FILE` is strictly validated as `<bili_data_dir>/ca/combined-ca.pem`.
//! - Red Line #3: never force-kills running engines on config change; computes
//!   `bili_harness_needs_restart` so users reclaim idle engines via `UiCommand::ReclaimIdleProcess`.
//! - Red Line #4: zero idle timer polling; only probes on explicit commands, thread selection,
//!   or turn completion, and preserves prior session stats on transient errors.

use super::*;
use crate::harness::bili::{
    BiliLaunchContext, DEFAULT_BILI_HTTP_TIMEOUT, DEFAULT_BILI_PLUGIN_INSTALL_TIMEOUT,
    ManagedBiliProcessState, build_bili_launch_injection, default_bili_data_dirs,
    discover_bili_binary_detailed, fetch_bili_session_offload, format_hms_now,
    inspect_pi_plugin_status, install_bili_pi_plugin, probe_bili_endpoint,
    resolve_codex_combined_ca,
};
use crate::model::{
    BiliActionFeedback, BiliActionKind, BiliConfig, BiliEnvFingerprint, BiliRunMode,
    BiliRuntimeSnapshot, BiliServiceStatus, BiliSessionOffload, validate_bili_endpoint,
};

/// Bounded startup readiness probe backoff schedule for `StartBiliService` / `RestartBiliService`.
const BILI_STARTUP_PROBE_BACKOFF_MS: &[u64] = &[150, 300, 600, 1000, 1500];

impl CoreWorker {
    pub(super) fn prune_finished_bili_workers(&mut self) {
        let mut idx = 0;
        while idx < self.bili_workers.len() {
            if self.bili_workers[idx].is_finished() {
                let handle = self.bili_workers.swap_remove(idx);
                let _ = handle.join();
            } else {
                idx += 1;
            }
        }
    }

    pub(super) fn shutdown_bili(&mut self) {
        self.bili_cancel.store(true, Ordering::Release);
        let _ = self.bili_manager.stop_managed();
        for handle in std::mem::take(&mut self.bili_workers) {
            let _ = handle.join();
        }
        self.bili_session_in_flight.clear();
    }

    pub(super) fn active_bili_endpoint(&self) -> Option<String> {
        match (&self.bili_config.mode, &self.bili_service_status) {
            (BiliRunMode::Managed, BiliServiceStatus::Running { port, .. }) => {
                Some(format!("http://127.0.0.1:{port}"))
            }
            (BiliRunMode::Managed, _) => self
                .bili_manager
                .managed_port()
                .map(|port| format!("http://127.0.0.1:{port}"))
                .or_else(|| self.bili_config.configured_endpoint()),
            (BiliRunMode::External { .. }, _) => self.bili_config.configured_endpoint(),
        }
    }

    pub(super) fn current_bili_launch_context(&self) -> BiliLaunchContext {
        BiliLaunchContext {
            config: self.bili_config.clone(),
            service_status: self.bili_service_status.clone(),
            pi_plugin_installed: self.bili_pi_plugin.installed == Some(true),
            codex_combined_ca_path: self.bili_codex_ca_path.clone(),
        }
    }

    pub(super) fn current_target_bili_fingerprint(
        &self,
        harness: HarnessKind,
    ) -> BiliEnvFingerprint {
        let ctx = self.current_bili_launch_context();
        build_bili_launch_injection(harness, &ctx, &[], None).fingerprint
    }

    fn compute_bili_target_fingerprints(&self) -> BTreeMap<HarnessKind, BiliEnvFingerprint> {
        let ctx = self.current_bili_launch_context();
        BTreeMap::from([
            (
                HarnessKind::Codex,
                build_bili_launch_injection(HarnessKind::Codex, &ctx, &[], None).fingerprint,
            ),
            (
                HarnessKind::Pi,
                build_bili_launch_injection(HarnessKind::Pi, &ctx, &[], None).fingerprint,
            ),
            (
                HarnessKind::Agy,
                build_bili_launch_injection(HarnessKind::Agy, &ctx, &[], None).fingerprint,
            ),
        ])
    }

    fn compute_bili_harness_needs_restart(
        &self,
        targets: &BTreeMap<HarnessKind, BiliEnvFingerprint>,
    ) -> BTreeMap<HarnessKind, bool> {
        let codex_target = targets
            .get(&HarnessKind::Codex)
            .cloned()
            .unwrap_or_else(BiliEnvFingerprint::inactive);
        let pi_target = targets
            .get(&HarnessKind::Pi)
            .cloned()
            .unwrap_or_else(BiliEnvFingerprint::inactive);
        let agy_target = targets
            .get(&HarnessKind::Agy)
            .cloned()
            .unwrap_or_else(BiliEnvFingerprint::inactive);

        let codex_needs = self.codex_client.is_some()
            && self
                .codex_bili_fingerprint
                .as_ref()
                .is_some_and(|spawned| spawned != &codex_target);
        let pi_needs = self.pi_clients.keys().any(|tid| {
            self.pi_bili_fingerprints
                .get(tid)
                .is_some_and(|spawned| spawned != &pi_target)
        });
        let agy_needs = self.agy_clients.keys().any(|tid| {
            self.agy_bili_fingerprints
                .get(tid)
                .is_some_and(|spawned| spawned != &agy_target)
        });

        BTreeMap::from([
            (HarnessKind::Codex, codex_needs),
            (HarnessKind::Pi, pi_needs),
            (HarnessKind::Agy, agy_needs),
        ])
    }

    pub(super) fn build_bili_runtime_snapshot(
        &self,
        targets: BTreeMap<HarnessKind, BiliEnvFingerprint>,
    ) -> BiliRuntimeSnapshot {
        let endpoint = self.active_bili_endpoint();
        let dashboard_url = if self.bili_service_status.is_running() {
            endpoint.as_ref().map(|ep| format!("{ep}/__bili/"))
        } else {
            None
        };
        BiliRuntimeSnapshot {
            config: self.bili_config.clone(),
            service_status: self.bili_service_status.clone(),
            discovered_binary: self.bili_discovered_binary.clone(),
            endpoint,
            dashboard_url,
            pi_plugin: self.bili_pi_plugin.clone(),
            codex_combined_ca_path: self.bili_codex_ca_path.clone(),
            codex_ca_missing_reason: self.bili_codex_ca_missing_reason.clone(),
            harness_needs_restart: self.bili_harness_needs_restart.clone(),
            target_fingerprints: targets,
            last_checked_at: self.bili_last_checked_at.clone(),
            last_error: self.bili_last_error.clone(),
        }
    }

    /// Synchronizes [`BiliLaunchInjector`], recomputes `bili_harness_needs_restart`, and emits
    /// `CoreEvent::BiliServiceStatusUpdated` when `emit_always` is `true` or restart flags changed.
    pub(super) fn sync_bili_injector_and_restart_flags(&mut self, emit_always: bool) {
        let ctx = self.current_bili_launch_context();
        self.bili_injector.update(ctx);
        let targets = self.compute_bili_target_fingerprints();
        let next_needs_restart = self.compute_bili_harness_needs_restart(&targets);
        let changed = next_needs_restart != self.bili_harness_needs_restart;
        self.bili_harness_needs_restart = next_needs_restart;
        if emit_always || changed {
            let snapshot = self.build_bili_runtime_snapshot(targets);
            self.emit(CoreEvent::BiliServiceStatusUpdated(snapshot));
        }
    }

    pub(super) fn record_codex_bili_spawn_fingerprint(&mut self) {
        let fp = self.current_target_bili_fingerprint(HarnessKind::Codex);
        self.codex_bili_fingerprint = Some(fp);
        self.sync_bili_injector_and_restart_flags(false);
    }

    pub(super) fn clear_codex_bili_spawn_fingerprint(&mut self) {
        if self.codex_bili_fingerprint.take().is_some() {
            self.sync_bili_injector_and_restart_flags(false);
        }
    }

    pub(super) fn record_pi_bili_spawn_fingerprint(&mut self, thread_id: &str) {
        let fp = self.current_target_bili_fingerprint(HarnessKind::Pi);
        self.pi_bili_fingerprints.insert(thread_id.to_string(), fp);
        self.sync_bili_injector_and_restart_flags(false);
    }

    pub(super) fn clear_pi_bili_spawn_fingerprint(&mut self, thread_id: &str) {
        if self.pi_bili_fingerprints.remove(thread_id).is_some() {
            self.sync_bili_injector_and_restart_flags(false);
        }
    }

    pub(super) fn record_agy_bili_spawn_fingerprint(&mut self, thread_id: &str) {
        let fp = self.current_target_bili_fingerprint(HarnessKind::Agy);
        self.agy_bili_fingerprints.insert(thread_id.to_string(), fp);
        self.sync_bili_injector_and_restart_flags(false);
    }

    pub(super) fn clear_agy_bili_spawn_fingerprint(&mut self, thread_id: &str) {
        if self.agy_bili_fingerprints.remove(thread_id).is_some() {
            self.sync_bili_injector_and_restart_flags(false);
        }
    }

    fn refresh_bili_local_metadata(&mut self) {
        self.bili_discovered_binary =
            discover_bili_binary_detailed(self.bili_config.binary_override.as_deref());
        self.bili_pi_plugin = inspect_pi_plugin_status(None);
        let ca = resolve_codex_combined_ca(
            self.bili_codex_ca_path.as_deref(),
            None,
            &default_bili_data_dirs(),
        );
        self.bili_codex_ca_path = ca.combined_ca_path;
        self.bili_codex_ca_missing_reason = ca.missing_reason;
    }

    pub(super) fn handle_set_bili_config(&mut self, config: BiliConfig) {
        self.prune_finished_bili_workers();
        let next = config.normalized();
        let switched_managed_to_external = matches!(self.bili_config.mode, BiliRunMode::Managed)
            && matches!(next.mode, BiliRunMode::External { .. });
        let switched_external_to_managed = matches!(self.bili_config.mode, BiliRunMode::External { .. })
            && matches!(next.mode, BiliRunMode::Managed);
        let external_endpoint_changed = match (&self.bili_config.mode, &next.mode) {
            (BiliRunMode::External { endpoint: old }, BiliRunMode::External { endpoint: new }) => {
                old != new
            }
            _ => false,
        };
        let port_changed_in_managed = matches!(self.bili_config.mode, BiliRunMode::Managed)
            && matches!(next.mode, BiliRunMode::Managed)
            && self.bili_config.effective_managed_port() != next.effective_managed_port();

        if switched_managed_to_external {
            let _ = self.bili_manager.stop_managed();
            self.bili_service_status = BiliServiceStatus::Stopped;
            self.bili_last_error = None;
            self.bili_codex_ca_path = None;
        } else if switched_external_to_managed {
            // Reset any stale External running status & CA hint so Managed mode never inherits
            // an old External service state or injects the old External port into new engines.
            self.bili_codex_ca_path = None;
            self.bili_last_error = None;
            match self.bili_manager.check_managed_state() {
                ManagedBiliProcessState::Alive { .. } => {}
                ManagedBiliProcessState::NotRunning => {
                    self.bili_service_status = BiliServiceStatus::Stopped;
                }
                ManagedBiliProcessState::Exited { detail, .. } => {
                    self.bili_service_status = BiliServiceStatus::Unreachable(detail.clone());
                    self.bili_last_error = Some(detail);
                }
            }
        } else if external_endpoint_changed {
            // Invalidate prior External running status immediately so drift & new spawns never
            // observe the old External port while the new endpoint is being validated/probed.
            self.bili_service_status = BiliServiceStatus::Stopped;
            self.bili_last_error = None;
            self.bili_codex_ca_path = None;
        }

        self.bili_config = next;
        self.bili_probe_generation = self.bili_probe_generation.saturating_add(1);
        self.refresh_bili_local_metadata();

        let external_validation_err = match &self.bili_config.mode {
            BiliRunMode::External { endpoint } => validate_bili_endpoint(endpoint).err(),
            BiliRunMode::Managed => None,
        };

        if let Some(err) = external_validation_err {
            if self.bili_config.enabled {
                self.bili_service_status = BiliServiceStatus::Unreachable(err.clone());
                self.bili_last_error = Some(err);
            } else {
                self.bili_service_status = BiliServiceStatus::Stopped;
                self.bili_last_error = Some(err);
            }
            self.sync_bili_injector_and_restart_flags(true);
            return;
        }

        if !self.bili_config.enabled && self.bili_manager.managed_port().is_none() {
            self.bili_service_status = BiliServiceStatus::Stopped;
            self.bili_last_error = None;
        } else if port_changed_in_managed && self.bili_manager.managed_port().is_none() {
            self.bili_service_status = BiliServiceStatus::Stopped;
        }

        // Red Line #3: never force-kill running engines here; only compute & broadcast drift.
        self.sync_bili_injector_and_restart_flags(true);

        if self.bili_config.enabled && matches!(self.bili_config.mode, BiliRunMode::External { .. })
        {
            self.spawn_bili_status_probe(None);
        }
    }

    pub(super) fn handle_start_bili_service(&mut self, action: BiliActionKind) {
        self.prune_finished_bili_workers();
        self.refresh_bili_local_metadata();
        self.bili_probe_generation = self.bili_probe_generation.saturating_add(1);

        match &self.bili_config.mode {
            BiliRunMode::Managed => match self.bili_manager.start_managed(&self.bili_config) {
                Ok(port) => {
                    self.bili_service_status = BiliServiceStatus::Starting;
                    self.bili_last_error = None;
                    self.sync_bili_injector_and_restart_flags(true);
                    self.spawn_bili_startup_readiness_probe(port, action);
                }
                Err(err) => {
                    self.bili_service_status =
                        BiliServiceStatus::Unreachable(err.message.clone());
                    self.bili_last_error = Some(err.message.clone());
                    self.bili_last_checked_at = Some(format_hms_now());
                    self.sync_bili_injector_and_restart_flags(true);
                    self.emit(CoreEvent::BiliActionFeedback(BiliActionFeedback {
                        action,
                        ok: false,
                        message: err.message,
                    }));
                }
            },
            BiliRunMode::External { endpoint } => {
                if let Err(err) = validate_bili_endpoint(endpoint) {
                    self.bili_service_status = BiliServiceStatus::Unreachable(err.clone());
                    self.bili_last_error = Some(err.clone());
                    self.bili_last_checked_at = Some(format_hms_now());
                    self.sync_bili_injector_and_restart_flags(true);
                    self.emit(CoreEvent::BiliActionFeedback(BiliActionFeedback {
                        action,
                        ok: false,
                        message: err,
                    }));
                    return;
                }
                self.bili_service_status = BiliServiceStatus::Starting;
                self.bili_last_error = None;
                self.sync_bili_injector_and_restart_flags(true);
                self.spawn_bili_status_probe(Some(action));
            }
        }
    }

    pub(super) fn handle_stop_bili_service(&mut self) {
        self.prune_finished_bili_workers();
        self.bili_probe_generation = self.bili_probe_generation.saturating_add(1);
        match self.bili_manager.stop_managed() {
            Ok(was_running) => {
                self.bili_service_status = BiliServiceStatus::Stopped;
                self.bili_last_error = None;
                self.bili_last_checked_at = Some(format_hms_now());
                self.sync_bili_injector_and_restart_flags(true);
                self.emit(CoreEvent::BiliActionFeedback(BiliActionFeedback {
                    action: BiliActionKind::StopService,
                    ok: true,
                    message: if was_running {
                        "已停止托管 bili 服务".to_string()
                    } else {
                        "托管 bili 服务未运行".to_string()
                    },
                }));
            }
            Err(err) => {
                self.bili_last_error = Some(err.message.clone());
                self.sync_bili_injector_and_restart_flags(true);
                self.emit(CoreEvent::BiliActionFeedback(BiliActionFeedback {
                    action: BiliActionKind::StopService,
                    ok: false,
                    message: err.message,
                }));
            }
        }
    }

    pub(super) fn handle_restart_bili_service(&mut self) {
        self.prune_finished_bili_workers();
        if let Err(err) = self.bili_manager.stop_managed() {
            self.bili_last_error = Some(err.message.clone());
            self.sync_bili_injector_and_restart_flags(true);
            self.emit(CoreEvent::BiliActionFeedback(BiliActionFeedback {
                action: BiliActionKind::RestartService,
                ok: false,
                message: err.message,
            }));
            return;
        }
        self.handle_start_bili_service(BiliActionKind::RestartService);
    }

    pub(super) fn handle_refresh_bili_status(&mut self) {
        self.prune_finished_bili_workers();
        self.bili_probe_generation = self.bili_probe_generation.saturating_add(1);

        match &self.bili_config.mode {
            BiliRunMode::Managed => match self.bili_manager.check_managed_state() {
                ManagedBiliProcessState::NotRunning => {
                    self.refresh_bili_local_metadata();
                    self.bili_service_status = BiliServiceStatus::Stopped;
                    self.bili_last_error = None;
                    self.bili_last_checked_at = Some(format_hms_now());
                    self.sync_bili_injector_and_restart_flags(true);
                }
                ManagedBiliProcessState::Exited { detail, .. } => {
                    self.refresh_bili_local_metadata();
                    self.bili_service_status = BiliServiceStatus::Unreachable(detail.clone());
                    self.bili_last_error = Some(detail);
                    self.bili_last_checked_at = Some(format_hms_now());
                    self.sync_bili_injector_and_restart_flags(true);
                }
                ManagedBiliProcessState::Alive { .. } => {
                    self.spawn_bili_status_probe(None);
                }
            },
            BiliRunMode::External { endpoint } => {
                if let Err(err) = validate_bili_endpoint(endpoint) {
                    self.refresh_bili_local_metadata();
                    self.bili_service_status = BiliServiceStatus::Unreachable(err.clone());
                    self.bili_last_error = Some(err);
                    self.bili_last_checked_at = Some(format_hms_now());
                    self.sync_bili_injector_and_restart_flags(true);
                    return;
                }
                self.spawn_bili_status_probe(None);
            }
        }
    }

    fn spawn_bili_status_probe(&mut self, feedback_action: Option<BiliActionKind>) {
        let generation = self.bili_probe_generation;
        let endpoint = self.active_bili_endpoint();
        let binary_override = self.bili_config.binary_override.clone();
        let tx = self.async_result_tx.clone();
        let cancel = Arc::clone(&self.bili_cancel);
        let shared = Arc::clone(&self.shared);

        let spawn_res = thread::Builder::new()
            .name("bili-status-probe".to_string())
            .spawn(move || {
                if cancel.load(Ordering::Acquire)
                    || shared.shutdown_requested.load(Ordering::Acquire)
                {
                    return;
                }
                let discovered_binary = discover_bili_binary_detailed(binary_override.as_deref());
                let pi_plugin = inspect_pi_plugin_status(None);
                let checked_at = format_hms_now();

                let (service_status, reported_ca, reported_data_dir, error) =
                    if let Some(ref ep) = endpoint {
                        let probe = probe_bili_endpoint(ep, DEFAULT_BILI_HTTP_TIMEOUT);
                        (
                            probe.status,
                            probe.combined_ca_path,
                            probe.data_dir,
                            probe.error,
                        )
                    } else {
                        let msg = "未配置有效的 bili 服务地址".to_string();
                        (
                            BiliServiceStatus::Unreachable(msg.clone()),
                            None,
                            None,
                            Some(msg),
                        )
                    };

                let ca = resolve_codex_combined_ca(
                    reported_ca.as_deref(),
                    reported_data_dir.as_deref(),
                    &default_bili_data_dirs(),
                );
                let feedback = feedback_action.map(|action| match &service_status {
                    BiliServiceStatus::Running { port, version } => BiliActionFeedback {
                        action,
                        ok: true,
                        message: format!("bili 服务运行中（127.0.0.1:{port} · v{version}）"),
                    },
                    BiliServiceStatus::Degraded(reason) => BiliActionFeedback {
                        action,
                        ok: true,
                        message: format!("bili 服务已连接但处于降级状态：{reason}"),
                    },
                    BiliServiceStatus::Starting => BiliActionFeedback {
                        action,
                        ok: true,
                        message: "bili 服务正在启动中…".to_string(),
                    },
                    BiliServiceStatus::Unreachable(reason) => BiliActionFeedback {
                        action,
                        ok: false,
                        message: reason.clone(),
                    },
                    BiliServiceStatus::Stopped => BiliActionFeedback {
                        action,
                        ok: false,
                        message: "bili 服务未运行".to_string(),
                    },
                });

                let _ = tx.send(WorkerAsyncResult::BiliStatusProbed {
                    generation,
                    discovered_binary,
                    pi_plugin,
                    service_status,
                    codex_ca_path: ca.combined_ca_path,
                    codex_ca_missing_reason: ca.missing_reason,
                    checked_at,
                    error,
                    feedback,
                });
            });
        if let Ok(handle) = spawn_res {
            self.bili_workers.push(handle);
        }
    }

    fn spawn_bili_startup_readiness_probe(&mut self, port: u16, action: BiliActionKind) {
        let generation = self.bili_probe_generation;
        let endpoint = format!("http://127.0.0.1:{port}");
        let binary_override = self.bili_config.binary_override.clone();
        let tx = self.async_result_tx.clone();
        let cancel = Arc::clone(&self.bili_cancel);
        let shared = Arc::clone(&self.shared);

        let spawn_res = thread::Builder::new()
            .name("bili-startup-probe".to_string())
            .spawn(move || {
                let mut last_probe = None;
                for &delay_ms in BILI_STARTUP_PROBE_BACKOFF_MS {
                    let deadline = Instant::now() + Duration::from_millis(delay_ms);
                    while Instant::now() < deadline {
                        if cancel.load(Ordering::Acquire)
                            || shared.shutdown_requested.load(Ordering::Acquire)
                        {
                            return;
                        }
                        thread::sleep(Duration::from_millis(25));
                    }
                    if cancel.load(Ordering::Acquire)
                        || shared.shutdown_requested.load(Ordering::Acquire)
                    {
                        return;
                    }
                    let probe = probe_bili_endpoint(&endpoint, DEFAULT_BILI_HTTP_TIMEOUT);
                    let settled = matches!(
                        probe.status,
                        BiliServiceStatus::Running { .. } | BiliServiceStatus::Degraded(_)
                    );
                    last_probe = Some(probe);
                    if settled {
                        break;
                    }
                }
                if cancel.load(Ordering::Acquire)
                    || shared.shutdown_requested.load(Ordering::Acquire)
                {
                    return;
                }
                let discovered_binary = discover_bili_binary_detailed(binary_override.as_deref());
                let pi_plugin = inspect_pi_plugin_status(None);
                let checked_at = format_hms_now();
                let probe = last_probe.unwrap_or_else(|| {
                    probe_bili_endpoint(&endpoint, DEFAULT_BILI_HTTP_TIMEOUT)
                });
                let ca = resolve_codex_combined_ca(
                    probe.combined_ca_path.as_deref(),
                    probe.data_dir.as_deref(),
                    &default_bili_data_dirs(),
                );
                let feedback = match &probe.status {
                    BiliServiceStatus::Running { port, version } => BiliActionFeedback {
                        action,
                        ok: true,
                        message: format!("托管 bili 服务已就绪（127.0.0.1:{port} · v{version}）"),
                    },
                    BiliServiceStatus::Degraded(reason) => BiliActionFeedback {
                        action,
                        ok: true,
                        message: format!("托管 bili 已启动但存储降级：{reason}"),
                    },
                    BiliServiceStatus::Starting => BiliActionFeedback {
                        action,
                        ok: true,
                        message: "托管 bili 仍在启动初始化中，请稍后手动刷新状态".to_string(),
                    },
                    BiliServiceStatus::Unreachable(reason) => BiliActionFeedback {
                        action,
                        ok: false,
                        message: format!("托管 bili 启动后未就绪：{reason}"),
                    },
                    BiliServiceStatus::Stopped => BiliActionFeedback {
                        action,
                        ok: false,
                        message: "托管 bili 未运行".to_string(),
                    },
                };

                let _ = tx.send(WorkerAsyncResult::BiliStatusProbed {
                    generation,
                    discovered_binary,
                    pi_plugin,
                    service_status: probe.status,
                    codex_ca_path: ca.combined_ca_path,
                    codex_ca_missing_reason: ca.missing_reason,
                    checked_at,
                    error: probe.error,
                    feedback: Some(feedback),
                });
            });
        if let Ok(handle) = spawn_res {
            self.bili_workers.push(handle);
        }
    }

    pub(super) fn handle_install_bili_pi_plugin(&mut self) {
        self.prune_finished_bili_workers();
        let binary_override = self.bili_config.binary_override.clone();
        let tx = self.async_result_tx.clone();
        let cancel = Arc::clone(&self.bili_cancel);
        let shared = Arc::clone(&self.shared);

        let spawn_res = thread::Builder::new()
            .name("bili-pi-plugin-install".to_string())
            .spawn(move || {
                if cancel.load(Ordering::Acquire)
                    || shared.shutdown_requested.load(Ordering::Acquire)
                {
                    return;
                }
                let result = install_bili_pi_plugin(
                    binary_override.as_deref(),
                    DEFAULT_BILI_PLUGIN_INSTALL_TIMEOUT,
                );
                let pi_plugin = inspect_pi_plugin_status(None);
                let _ = tx.send(WorkerAsyncResult::BiliPiPluginInstalled { result, pi_plugin });
            });
        if let Ok(handle) = spawn_res {
            self.bili_workers.push(handle);
        }
    }

    pub(super) fn handle_test_bili_endpoint(&mut self, endpoint: String) {
        self.prune_finished_bili_workers();
        let tx = self.async_result_tx.clone();
        let cancel = Arc::clone(&self.bili_cancel);
        let shared = Arc::clone(&self.shared);

        let spawn_res = thread::Builder::new()
            .name("bili-endpoint-test".to_string())
            .spawn(move || {
                if cancel.load(Ordering::Acquire)
                    || shared.shutdown_requested.load(Ordering::Acquire)
                {
                    return;
                }
                let probe = probe_bili_endpoint(&endpoint, DEFAULT_BILI_HTTP_TIMEOUT);
                let feedback = match probe.status {
                    BiliServiceStatus::Running { port, version } => BiliActionFeedback {
                        action: BiliActionKind::TestEndpoint,
                        ok: true,
                        message: format!("连接成功：{}（端口 {port} · v{version}）", probe.endpoint),
                    },
                    BiliServiceStatus::Degraded(reason) => BiliActionFeedback {
                        action: BiliActionKind::TestEndpoint,
                        ok: true,
                        message: format!("连接成功但服务降级：{reason}"),
                    },
                    BiliServiceStatus::Starting => BiliActionFeedback {
                        action: BiliActionKind::TestEndpoint,
                        ok: true,
                        message: format!("目标 bili 服务正在启动中：{}", probe.endpoint),
                    },
                    BiliServiceStatus::Unreachable(reason) => BiliActionFeedback {
                        action: BiliActionKind::TestEndpoint,
                        ok: false,
                        message: format!("连接失败：{reason}"),
                    },
                    BiliServiceStatus::Stopped => BiliActionFeedback {
                        action: BiliActionKind::TestEndpoint,
                        ok: false,
                        message: "目标 bili 服务未运行".to_string(),
                    },
                };
                let _ = tx.send(WorkerAsyncResult::BiliEndpointTested { feedback });
            });
        if let Ok(handle) = spawn_res {
            self.bili_workers.push(handle);
        }
    }

    /// On-demand per-thread `/__bili/plugin/status?conversationId=<native_id>` observer.
    ///
    /// Called only from explicit `UiCommand::RefreshBiliSessionOffload`, `SelectThread`, or turn
    /// completion — NEVER from an idle timer (Red Line #4).
    pub(super) fn trigger_bili_session_offload_refresh(
        &mut self,
        thread_id: &str,
        explicit: bool,
        now: i64,
    ) {
        self.prune_finished_bili_workers();
        if !self.bili_config.enabled {
            if explicit {
                self.emit(CoreEvent::BiliSessionOffloadUpdated {
                    thread_id: thread_id.to_string(),
                    offload: None,
                    refreshing: false,
                    error: None,
                });
            }
            return;
        }

        let thread_meta = self.db.get_thread_metadata(thread_id, now).ok().flatten();
        let harness = thread_meta.as_ref().map(|m| m.harness);
        if !explicit
            && let Some(h) = harness
            && !self.bili_config.is_harness_enabled(h)
        {
            return;
        }

        let native_id = self
            .agy_session_ids
            .get(thread_id)
            .cloned()
            .or_else(|| thread_meta.and_then(|m| m.native_session_id))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let Some(native_id) = native_id else {
            if explicit {
                self.emit(CoreEvent::BiliSessionOffloadUpdated {
                    thread_id: thread_id.to_string(),
                    offload: Some(BiliSessionOffload {
                        route: None,
                        stats: None,
                        sampled_at: Some(format_hms_now()),
                        phase: None,
                        native_session_id: None,
                        source_endpoint: None,
                    }),
                    refreshing: false,
                    error: None,
                });
            }
            return;
        };

        let is_service_queryable = matches!(
            self.bili_service_status,
            BiliServiceStatus::Running { .. } | BiliServiceStatus::Degraded(_)
        );
        if !is_service_queryable {
            if explicit {
                self.emit(CoreEvent::BiliSessionOffloadUpdated {
                    thread_id: thread_id.to_string(),
                    offload: None,
                    refreshing: false,
                    error: Some("bili 服务当前未就绪，无法采样会话卸载数据".to_string()),
                });
            }
            return;
        }

        let Some(endpoint) = self.active_bili_endpoint() else {
            if explicit {
                self.emit(CoreEvent::BiliSessionOffloadUpdated {
                    thread_id: thread_id.to_string(),
                    offload: None,
                    refreshing: false,
                    error: Some("未解析到有效的 bili 服务地址".to_string()),
                });
            }
            return;
        };

        if self.bili_session_in_flight.contains(thread_id) {
            return;
        }
        self.bili_session_in_flight.insert(thread_id.to_string());
        self.emit(CoreEvent::BiliSessionOffloadUpdated {
            thread_id: thread_id.to_string(),
            offload: None,
            refreshing: true,
            error: None,
        });

        let tid = thread_id.to_string();
        let tx = self.async_result_tx.clone();
        let cancel = Arc::clone(&self.bili_cancel);
        let shared = Arc::clone(&self.shared);
        let spawn_res = thread::Builder::new()
            .name("bili-session-probe".to_string())
            .spawn(move || {
                if cancel.load(Ordering::Acquire)
                    || shared.shutdown_requested.load(Ordering::Acquire)
                {
                    return;
                }
                let result = fetch_bili_session_offload(
                    &endpoint,
                    &native_id,
                    format_hms_now(),
                    DEFAULT_BILI_HTTP_TIMEOUT,
                );
                let _ = tx.send(WorkerAsyncResult::BiliSessionOffloadFetched {
                    thread_id: tid,
                    result,
                });
            });
        if let Ok(handle) = spawn_res {
            self.bili_workers.push(handle);
        } else {
            self.bili_session_in_flight.remove(thread_id);
            self.emit(CoreEvent::BiliSessionOffloadUpdated {
                thread_id: thread_id.to_string(),
                offload: None,
                refreshing: false,
                error: Some("无法启动 bili 会话状态采样线程".to_string()),
            });
        }
    }

    pub(super) fn handle_bili_status_probed(
        &mut self,
        generation: u64,
        discovered_binary: Option<crate::model::DiscoveredBiliBinary>,
        pi_plugin: crate::model::BiliPiPluginStatus,
        service_status: BiliServiceStatus,
        codex_ca_path: Option<PathBuf>,
        codex_ca_missing_reason: Option<String>,
        checked_at: String,
        error: Option<String>,
        feedback: Option<BiliActionFeedback>,
    ) {
        self.prune_finished_bili_workers();
        if generation < self.bili_probe_generation {
            return;
        }
        self.bili_discovered_binary = discovered_binary;
        self.bili_pi_plugin = pi_plugin;
        self.bili_service_status = service_status;
        self.bili_codex_ca_path = codex_ca_path;
        self.bili_codex_ca_missing_reason = codex_ca_missing_reason;
        self.bili_last_checked_at = Some(checked_at);
        self.bili_last_error = error;
        self.sync_bili_injector_and_restart_flags(true);
        if let Some(fb) = feedback {
            self.emit(CoreEvent::BiliActionFeedback(fb));
        }
    }

    pub(super) fn handle_bili_session_offload_fetched(
        &mut self,
        thread_id: String,
        result: Result<BiliSessionOffload, HarnessError>,
    ) {
        self.prune_finished_bili_workers();
        self.bili_session_in_flight.remove(&thread_id);
        match result {
            Ok(offload) => {
                self.emit(CoreEvent::BiliSessionOffloadUpdated {
                    thread_id,
                    offload: Some(offload),
                    refreshing: false,
                    error: None,
                });
            }
            Err(err) => {
                // Honest invariant: emit `offload: None` so Store preserves previous stats
                // rather than wiping or fabricating numbers.
                self.emit(CoreEvent::BiliSessionOffloadUpdated {
                    thread_id,
                    offload: None,
                    refreshing: false,
                    error: Some(err.message),
                });
            }
        }
    }

    pub(super) fn handle_bili_pi_plugin_installed(
        &mut self,
        result: Result<String, HarnessError>,
        pi_plugin: crate::model::BiliPiPluginStatus,
    ) {
        self.prune_finished_bili_workers();
        self.bili_pi_plugin = pi_plugin;
        self.sync_bili_injector_and_restart_flags(true);
        let feedback = match result {
            Ok(msg) => BiliActionFeedback {
                action: BiliActionKind::InstallPiPlugin,
                ok: true,
                message: msg,
            },
            Err(err) => BiliActionFeedback {
                action: BiliActionKind::InstallPiPlugin,
                ok: false,
                message: err.message,
            },
        };
        self.emit(CoreEvent::BiliActionFeedback(feedback));
    }
}
