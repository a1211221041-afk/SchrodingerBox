//! agy client lifecycle, catalog/config overrides, prompt dispatch, disconnect handling, event stream processing, and background/wake observation.

use super::*;
use crate::harness::agy::{AgyModeEntry, extract_agy_plan_from_tool_call, is_agy_plan_tool_call};
use crate::model::{
    AgyBackgroundSubagentItem, AgyBackgroundTaskItem, AgyModeOption, AgyPlanSnapshot,
    InteractionResolution, WorktreePolicy,
};

impl CoreWorker {
    pub(super) fn effective_worktree_forbid_dirs(
        &self,
        local_tid: &str,
        workspace_id: &str,
    ) -> Vec<String> {
        let mut dirs = Vec::new();
        let cwd = self
            .db
            .get_thread_working_dir(local_tid)
            .ok()
            .flatten()
            .or_else(|| self.db.get_project_path(workspace_id).ok().flatten())
            .filter(|s| !s.trim().is_empty());
        if let Some(ref path) = cwd
            && let Ok(related) = self.db.collect_related_forbid_worktree_dirs(path)
        {
            for d in related {
                if !dirs.contains(&d) {
                    dirs.push(d);
                }
            }
        }
        if self.db.get_project_worktree_policy(workspace_id).ok().flatten()
            == Some(WorktreePolicy::Forbid)
            && let Some(proj_path) = self.db.get_project_path(workspace_id).ok().flatten()
        {
            let norm = crate::model::normalize_local_workspace_path(&proj_path);
            if !norm.is_empty() && !dirs.contains(&norm) {
                dirs.push(norm);
            }
        }
        dirs.sort();
        dirs
    }

    pub(super) fn build_session_instructions_for_thread(
        &self,
        local_tid: &str,
        workspace_id: &str,
    ) -> String {
        let base = workbench_cli_system_instructions();
        let forbid_dirs = self.effective_worktree_forbid_dirs(local_tid, workspace_id);
        match crate::delegation::format_worktree_forbid_instructions(&forbid_dirs) {
            Some(block) => format!("{base} {block}"),
            None => base.to_string(),
        }
    }

    pub(super) fn apply_worktree_forbid_prompt_prefix(
        &self,
        local_tid: &str,
        workspace_id: &str,
        content: &str,
    ) -> String {
        let forbid_dirs = self.effective_worktree_forbid_dirs(local_tid, workspace_id);
        match crate::delegation::format_worktree_forbid_instructions(&forbid_dirs) {
            Some(block) => format!("{block}\n\n{content}"),
            None => content.to_string(),
        }
    }

    pub(super) fn trigger_agy_quota_refresh(&mut self, force: bool) {
        const QUOTA_COOLDOWN_MS: u64 = 300_000;
        const QUOTA_MAX_BACKOFF_MS: u64 = 3_600_000;

        if self.agy_quota_in_flight {
            return;
        }
        let target: Option<(Option<PathBuf>, Vec<(String, String)>)> = match &self.agy_quota_mode {
            CoreAgyMode::Disabled => None,
            CoreAgyMode::AutoDiscover { override_path } => Some((override_path.clone(), Vec::new())),
            CoreAgyMode::CustomLaunch(cfg) => Some((Some(cfg.program.clone()), cfg.env.clone())),
        };
        let Some((override_or_program, extra_env)) = target else {
            if force {
                self.emit(CoreEvent::AgyQuotaUpdated {
                    quota: self.agy_quota.clone(),
                    refreshing: false,
                    error: Some("agy 适配器未启用".to_string()),
                });
            }
            return;
        };

        if !force
            && let Some(last) = self.agy_quota_last_fetched_at
        {
            let shift = self.agy_quota_failure_count.min(4);
            let cooldown_ms = QUOTA_COOLDOWN_MS
                .saturating_mul(1u64 << shift)
                .min(QUOTA_MAX_BACKOFF_MS);
            if last.elapsed() < Duration::from_millis(cooldown_ms) {
                return;
            }
        }

        let is_custom = matches!(self.agy_quota_mode, CoreAgyMode::CustomLaunch(_));
        let cwd = self
            .db
            .list_projects(unix_epoch_ms())
            .ok()
            .and_then(|projects| {
                projects
                    .into_iter()
                    .map(|p| PathBuf::from(p.path))
                    .find(|p| p.is_dir())
            })
            .or_else(|| std::env::current_dir().ok());

        self.agy_quota_in_flight = true;
        self.emit(CoreEvent::AgyQuotaUpdated {
            quota: self.agy_quota.clone(),
            refreshing: true,
            error: None,
        });

        let tx = self.async_result_tx.clone();
        let shared_cancel = Arc::clone(&self.shared);
        let (done_tx, done_rx) = flume::bounded::<()>(1);
        let spawn_res = thread::Builder::new()
            .name("agy-quota-fetch".to_string())
            .spawn(move || {
                struct QuotaInFlightGuard {
                    tx: Sender<WorkerAsyncResult>,
                    done_tx: Sender<()>,
                    force: bool,
                    sent: bool,
                }
                impl Drop for QuotaInFlightGuard {
                    fn drop(&mut self) {
                        if !self.sent {
                            let _ = self.tx.send(WorkerAsyncResult::AgyQuotaFetched {
                                result: Err(AgyQuotaFetchError::from_kind(
                                    AgyQuotaErrorKind::ProcessFailed,
                                    None,
                                )),
                                force: self.force,
                            });
                        }
                        let _ = self.done_tx.try_send(());
                    }
                }
                let mut guard = QuotaInFlightGuard {
                    tx: tx.clone(),
                    done_tx,
                    force,
                    sent: false,
                };
                let program = if is_custom {
                    override_or_program
                } else {
                    crate::process::discover_agy_binary(override_or_program.as_deref())
                };
                let result = match program {
                    Some(bin) => fetch_agy_quota_cancellable(
                        &bin,
                        cwd.as_deref(),
                        &extra_env,
                        DEFAULT_AGY_QUOTA_TIMEOUT,
                        &shared_cancel.shutdown_requested,
                    ),
                    None => Err(AgyQuotaFetchError::from_kind(
                        AgyQuotaErrorKind::BinaryNotFound,
                        None,
                    )),
                };
                guard.sent = true;
                let _ = tx.send(WorkerAsyncResult::AgyQuotaFetched { result, force });
            });
        match spawn_res {
            Ok(handle) => {
                self.agy_quota_worker = Some(handle);
                self.agy_quota_done_rx = Some(done_rx);
            }
            Err(_) => {
                self.agy_quota_in_flight = false;
                self.emit(CoreEvent::AgyQuotaUpdated {
                    quota: self.agy_quota.clone(),
                    refreshing: false,
                    error: Some("无法启动 agy 额度查询后台线程".to_string()),
                });
            }
        }
    }

    pub(super) fn schedule_agy_usage_collect(
        &mut self,
        local_tid: &str,
        observation: AgyTurnObservation,
        now: i64,
    ) {
        let native_sid = self
            .agy_session_ids
            .get(local_tid)
            .cloned()
            .or_else(|| {
                self.db
                    .get_thread_metadata(local_tid, now)
                    .ok()
                    .flatten()
                    .and_then(|m| m.native_session_id)
            });
        let entry = self
            .agy_usage_generations
            .entry(local_tid.to_string())
            .or_insert(0);
        *entry = entry.saturating_add(1);
        let generation = *entry;
        if self.agy_usage_in_flight.contains(local_tid) {
            if let Some(existing) = self.agy_usage_queued.get_mut(local_tid) {
                existing.generation = generation;
                if native_sid.is_some() {
                    existing.native_sid = native_sid;
                }
                existing.observation.merge_newer(observation);
            } else {
                self.agy_usage_queued.insert(
                    local_tid.to_string(),
                    PendingAgyUsageCollect {
                        generation,
                        native_sid,
                        observation,
                    },
                );
            }
            return;
        }
        let job = PendingAgyUsageCollect {
            generation,
            native_sid,
            observation,
        };
        self.dispatch_agy_usage_collect_job(local_tid.to_string(), job);
    }

    pub(super) fn dispatch_agy_usage_collect_job(
        &mut self,
        thread_id: String,
        job: PendingAgyUsageCollect,
    ) {
        self.agy_usage_in_flight.insert(thread_id.clone());
        let tx = self.async_result_tx.clone();
        let agy_native_home = self.agy_native_home.clone();
        let pricing = Arc::clone(&self.price_catalog);
        let tid_bg = thread_id.clone();
        let generation = job.generation;
        let spawn_res = thread::Builder::new()
            .name("agy-usage-collect".to_string())
            .spawn(move || {
                struct UsageInFlightGuard {
                    tx: Sender<WorkerAsyncResult>,
                    thread_id: String,
                    generation: u64,
                    sent: bool,
                }
                impl Drop for UsageInFlightGuard {
                    fn drop(&mut self) {
                        if !self.sent {
                            let _ = self.tx.send(WorkerAsyncResult::AgyUsageCollected {
                                thread_id: self.thread_id.clone(),
                                generation: self.generation,
                                usage: crate::model::SessionUsageSnapshot::empty(),
                            });
                        }
                    }
                }
                let mut guard = UsageInFlightGuard {
                    tx: tx.clone(),
                    thread_id: tid_bg.clone(),
                    generation,
                    sent: false,
                };
                let usage = collect_agy_session_usage(
                    job.native_sid.as_deref(),
                    agy_native_home.as_deref(),
                    &job.observation,
                    &pricing,
                );
                guard.sent = true;
                let _ = tx.send(WorkerAsyncResult::AgyUsageCollected {
                    thread_id: tid_bg,
                    generation,
                    usage,
                });
            });
        if spawn_res.is_err() {
            self.agy_usage_in_flight.remove(&thread_id);
        }
    }

    pub(super) fn touch_agy_activity(&mut self, local_tid: &str) {
        if self.agy_clients.contains_key(local_tid) {
            self.agy_last_activity_at
                .insert(local_tid.to_string(), Instant::now());
        }
        self.agy_auto_reclaim_blocked_kinds.remove(local_tid);
    }

    pub(super) fn compute_agy_background_status(
        &self,
        local_tid: &str,
        native_status_override: Option<AgyNativeStatus>,
    ) -> AgyBackgroundStatus {
        let tracker = self.agy_background_trackers.get(local_tid);
        let detached_task_count = tracker.map_or(0, AgyBackgroundTracker::active_task_count);
        let running_subagent_count =
            tracker.map_or(0, AgyBackgroundTracker::running_subagent_count);
        let tasks: Vec<AgyBackgroundTaskItem> = tracker
            .map(|t| {
                t.active_tasks()
                    .values()
                    .map(|task| {
                        let summary = if !task.summary.trim().is_empty() {
                            task.summary.clone()
                        } else if let Some(ref cmd) = task.command
                            && !cmd.trim().is_empty()
                        {
                            crate::model::sanitize_single_line_summary(cmd)
                        } else {
                            task.tool_name.clone()
                        };
                        AgyBackgroundTaskItem {
                            task_id: task.task_id.clone(),
                            tool_item_id: task.tool_item_id.clone(),
                            tool_name: task.tool_name.clone(),
                            summary,
                            status: "运行中".to_string(),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        let subagents: Vec<AgyBackgroundSubagentItem> = tracker
            .map(|t| {
                t.running_subagents()
                    .values()
                    .map(|sub| AgyBackgroundSubagentItem {
                        subagent_id: sub.subagent_id.clone(),
                        tool_item_id: sub.tool_item_id.clone(),
                        description: if !sub.description.trim().is_empty() {
                            sub.description.clone()
                        } else {
                            sub.subagent_id.clone()
                        },
                        role: sub.role.clone(),
                        status: "运行中".to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let wake_observing = self
            .agy_wake_observers
            .get(local_tid)
            .is_some_and(AgyWakeObserver::is_observing);
        let native_status = native_status_override.unwrap_or_else(|| {
            self.agy_wake_observers
                .get(local_tid)
                .map_or(AgyNativeStatus::Unknown, AgyWakeObserver::last_native_status)
        });
        let (gate_state, _) = evaluate_agy_background_gate(
            detached_task_count,
            running_subagent_count,
            wake_observing,
            native_status,
        );
        let keepalive_active = !gate_state.is_explicitly_zero();
        let summary = format_agy_background_summary(
            detached_task_count,
            running_subagent_count,
            wake_observing,
            native_status,
        );
        AgyBackgroundStatus {
            detached_task_count,
            running_subagent_count,
            wake_observing,
            native_status: native_status.code().to_string(),
            keepalive_active,
            summary,
            tasks,
            subagents,
        }
    }

    pub(super) fn emit_agy_background_status(
        &mut self,
        local_tid: &str,
        native_status_override: Option<AgyNativeStatus>,
    ) -> AgyBackgroundStatus {
        if let Some(status) = native_status_override
            && let Some(obs) = self.agy_wake_observers.get_mut(local_tid)
        {
            obs.set_last_native_status(status);
        }
        let status = self.compute_agy_background_status(local_tid, native_status_override);
        if self.agy_last_emitted_bg_status.get(local_tid) != Some(&status) {
            self.agy_last_emitted_bg_status
                .insert(local_tid.to_string(), status.clone());
            self.emit(CoreEvent::AgyBackgroundStatusUpdated {
                thread_id: local_tid.to_string(),
                status: status.clone(),
            });
        }
        status
    }

    pub(super) fn shutdown_all_agy(&mut self) {
        self.shared
            .shutdown_requested
            .store(true, Ordering::Release);
        if let Some(done_rx) = self.agy_quota_done_rx.take()
            && done_rx.recv_timeout(Duration::from_secs(2)).is_ok()
            && let Some(handle) = self.agy_quota_worker.take()
        {
            let _ = handle.join();
        }
        self.agy_quota_worker = None;
        self.agy_quota_in_flight = false;
        self.session_credentials
            .revoke_for_harness(HarnessKind::Agy);
        let rxs = std::mem::take(&mut self.agy_reclaim_done_rxs);
        for (_, rx) in rxs {
            let _ = rx.recv_timeout(Duration::from_secs(4));
        }
        let workers = std::mem::take(&mut self.agy_reclaim_workers);
        for (_, handle) in workers {
            let _ = handle.join();
        }
        let clients = std::mem::take(&mut self.agy_clients);
        for (_, mut client) in clients {
            let _ = client.shutdown(Duration::from_secs(3));
        }
        for queue in self.agy_lifecycles.values_mut() {
            queue.finish_reclaim();
            queue.mark_stopped();
        }
        let active_agy_tids: Vec<String> = self.active_agy_turns.keys().cloned().collect();
        self.agy_lifecycles.clear();
        self.agy_last_activity_at.clear();
        self.agy_auto_reclaim_blocked_kinds.clear();
        self.agy_session_ids.clear();
        self.agy_config_options.clear();
        self.agy_available_models.clear();
        self.agy_prompt_image_support.clear();
        self.agy_current_modes.clear();
        self.agy_pending_mode_restore.clear();
        self.active_agy_turns.clear();
        self.agy_aborted_prompt_ids.clear();
        self.pending_agy_interactions.clear();
        self.agy_background_trackers.clear();
        self.agy_inflight_tools_by_wire_id.clear();
        self.agy_wake_observers.clear();
        self.agy_last_emitted_bg_status.clear();
        for tid in active_agy_tids {
            self.clear_child_turn_activity(&tid);
        }
    }

    pub(super) fn emit_agy_catalog(
        &self,
        config_options: &[AgyConfigOption],
        available_models: &[AgyAvailableModel],
        fallback_current_model: Option<&str>,
    ) -> (Option<String>, Option<ThinkingLevel>) {
        let (models, levels, current_model, current_thinking) =
            project_agy_config_options(config_options, available_models, fallback_current_model);
        if !models.is_empty() {
            self.emit(CoreEvent::ModelsLoaded {
                harness: HarnessKind::Agy,
                models,
            });
        }
        if !levels.is_empty() {
            self.emit(CoreEvent::ThinkingLevelsLoaded {
                harness: HarnessKind::Agy,
                levels,
            });
        }
        (current_model, current_thinking)
    }

    pub(super) fn sync_agy_thread_config_from_options(
        &mut self,
        local_tid: &str,
        current_model: Option<String>,
        current_thinking: Option<ThinkingLevel>,
        now: i64,
    ) {
        let Some(meta) = self.db.get_thread_metadata(local_tid, now).ok().flatten() else {
            return;
        };
        let next_model = current_model.or_else(|| meta.model_id.clone());
        let next_thinking = current_thinking.or(meta.thinking_level);
        if (next_model != meta.model_id || next_thinking != meta.thinking_level)
            && self
                .db
                .update_thread_config(local_tid, next_model.as_deref(), next_thinking, now)
                .unwrap_or(false)
        {
            self.emit(CoreEvent::ThreadConfigUpdated {
                thread_id: local_tid.to_string(),
                model_id: next_model,
                thinking_level: next_thinking,
            });
        }
    }

    pub(super) fn ensure_agy_client_for_thread(
        &mut self,
        local_tid: &str,
        workspace_id: &str,
        submitted_at: Option<Instant>,
        now: i64,
    ) -> Result<AgyEnsureOutcome, HarnessError> {
        self.ensure_agy_client_for_thread_inner(local_tid, workspace_id, submitted_at, None, now)
    }

    pub(super) fn ensure_agy_client_for_thread_with_launch_hint(
        &mut self,
        local_tid: &str,
        workspace_id: &str,
        submitted_at: Option<Instant>,
        force_skip_permissions: bool,
        now: i64,
    ) -> Result<AgyEnsureOutcome, HarnessError> {
        self.ensure_agy_client_for_thread_inner(
            local_tid,
            workspace_id,
            submitted_at,
            Some(force_skip_permissions),
            now,
        )
    }

    fn shutdown_agy_client_for_permission_restart(&mut self, local_tid: &str) {
        self.session_credentials
            .revoke_for_thread(local_tid, Some(HarnessKind::Agy));
        self.agy_session_ids.remove(local_tid);
        self.agy_aborted_prompt_ids.remove(local_tid);
        self.agy_background_trackers.remove(local_tid);
        self.agy_inflight_tools_by_wire_id.remove(local_tid);
        self.agy_wake_observers.remove(local_tid);
        self.agy_last_emitted_bg_status.remove(local_tid);
        self.agy_last_activity_at.remove(local_tid);
        self.agy_auto_reclaim_blocked_kinds.remove(local_tid);
        self.agy_config_options.remove(local_tid);
        self.agy_available_models.remove(local_tid);
        self.agy_prompt_image_support.remove(local_tid);
        self.agy_current_modes.remove(local_tid);
        self.agy_lifecycles.remove(local_tid);
        if let Some(mut client) = self.agy_clients.remove(local_tid) {
            let _ = client.cancel_all_pending_server_requests();
            // Do NOT send `session/close` here: we immediately cold-resume the preserved
            // `native_session_id` via `session/load` on the restarted process.
            let _ = client.shutdown(Duration::from_secs(2));
        }
    }

    fn ensure_agy_client_for_thread_inner(
        &mut self,
        local_tid: &str,
        workspace_id: &str,
        submitted_at: Option<Instant>,
        skip_permissions_override: Option<bool>,
        now: i64,
    ) -> Result<AgyEnsureOutcome, HarnessError> {
        if self
            .agy_lifecycles
            .get(local_tid)
            .is_some_and(ProcessLifecycleQueue::is_reclaiming)
        {
            return Err(HarnessError::new(
                "agy 空闲回收正在进行中，等待旧进程完全退出后再操作",
            ));
        }
        let saved_meta = self.db.get_thread_metadata(local_tid, now).ok().flatten();
        let mut saved_native_session_id = saved_meta
            .as_ref()
            .and_then(|m| m.native_session_id.clone())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let saved_mode = saved_meta
            .as_ref()
            .and_then(|m| m.permission_mode.as_deref())
            .map(AgyModeOption::normalize_mode_id)
            .filter(|s| !s.is_empty());
        let saved_is_skip_permissions = saved_mode
            .as_deref()
            .is_some_and(AgyModeOption::is_dangerously_skip_permissions_mode_id);
        let require_skip_permissions =
            skip_permissions_override.unwrap_or(saved_is_skip_permissions);

        if let (Some(existing_client), Some(sid)) = (
            self.agy_clients.get(local_tid),
            self.agy_session_ids.get(local_tid).cloned(),
        ) {
            let launched_with_skip = existing_client.launched_with_skip_permissions();
            if launched_with_skip == require_skip_permissions {
                self.touch_agy_activity(local_tid);
                return Ok(AgyEnsureOutcome {
                    session_id: sid,
                    cold_resumed: false,
                    resume_latency_ms: None,
                });
            }
            // Never kill an active turn or pending user interaction mid-flight; once the thread
            // is idle, the next prompt or mode ensure will restart the client with the new flag.
            let has_active_foreground = self.active_agy_turns.contains_key(local_tid)
                || self
                    .pending_agy_interactions
                    .values()
                    .any(|p| p.local_thread_id == local_tid);
            if has_active_foreground {
                self.touch_agy_activity(local_tid);
                return Ok(AgyEnsureOutcome {
                    session_id: sid,
                    cold_resumed: false,
                    resume_latency_ms: None,
                });
            }
            if self.agy_factory.is_none() {
                return Err(HarnessError::new("agy ACP 适配器未启用"));
            }
            if saved_native_session_id.is_none() {
                let _ = self
                    .db
                    .update_thread_native_session(local_tid, Some(&sid), now);
                saved_native_session_id = Some(sid.clone());
            }
            self.shutdown_agy_client_for_permission_restart(local_tid);
            let _ = self.db.append_journal_event(
                Some(local_tid),
                "agy.session.permission_restart",
                &serde_json::json!({
                    "native_session_id": saved_native_session_id.as_deref().unwrap_or(sid.as_str()),
                    "previous_skip_permissions": launched_with_skip,
                    "require_skip_permissions": require_skip_permissions,
                })
                .to_string(),
                now,
            );
        }
        let Some(ref factory) = self.agy_factory else {
            return Err(HarnessError::new("agy ACP 适配器未启用"));
        };

        let cwd_str = self
            .db
            .get_thread_working_dir(local_tid)
            .ok()
            .flatten()
            .or_else(|| self.db.get_project_path(workspace_id).ok().flatten())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                std::env::current_dir()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|_| ".".to_string())
            });

        let session_env = self.build_session_control_env(local_tid, HarnessKind::Agy);
        let req = AgySessionLaunchRequest {
            local_thread_id: local_tid.to_string(),
            cwd: Some(PathBuf::from(&cwd_str)),
            env: session_env,
            require_skip_permissions,
        };
        let mut client = match factory(&req) {
            Ok(client) => client,
            Err(err) => {
                self.session_credentials
                    .revoke_for_thread(local_tid, Some(HarnessKind::Agy));
                return Err(err);
            }
        };
        let init_res = match client.initialize() {
            Ok(init) => init,
            Err(err) => {
                let _ = client.shutdown(Duration::from_secs(2));
                self.session_credentials
                    .revoke_for_thread(local_tid, Some(HarnessKind::Agy));
                return Err(err);
            }
        };
        self.agy_prompt_image_support
            .insert(local_tid.to_string(), init_res.supports_image_prompt);

        let is_cold_resume = saved_native_session_id.is_some();
        let workbench_instructions_owned =
            self.build_session_instructions_for_thread(local_tid, workspace_id);
        let workbench_instructions = Some(workbench_instructions_owned.as_str());
        let mut open_res = if let Some(ref saved_sid) = saved_native_session_id {
            match client.session_load_with_system_prompt(
                saved_sid,
                &cwd_str,
                &[],
                workbench_instructions,
            ) {
                Ok(res) => {
                    if res.session_id.trim() != saved_sid {
                        let got = res.session_id.clone();
                        let _ = client.shutdown(Duration::from_secs(2));
                        self.session_credentials
                            .revoke_for_thread(local_tid, Some(HarnessKind::Agy));
                        return Err(HarnessError::new(format!(
                            "agy session/load 冷续返回的 sessionId 不匹配（期望 '{saved_sid}'，实际 '{got}'）"
                        )));
                    }
                    res
                }
                Err(err) => {
                    let _ = client.shutdown(Duration::from_secs(2));
                    self.session_credentials
                        .revoke_for_thread(local_tid, Some(HarnessKind::Agy));
                    return Err(err);
                }
            }
        } else {
            match client.session_new_with_system_prompt(&cwd_str, &[], workbench_instructions) {
                Ok(res) => res,
                Err(err) => {
                    let _ = client.shutdown(Duration::from_secs(2));
                    self.session_credentials
                        .revoke_for_thread(local_tid, Some(HarnessKind::Agy));
                    return Err(err);
                }
            }
        };

        let mut deferred_events = Vec::new();
        let response_has_current_mode = open_res
            .modes
            .as_ref()
            .and_then(|m| m.current_mode_id.as_deref())
            .is_some_and(|s| !s.trim().is_empty());
        for ev in std::mem::take(&mut open_res.retained_events) {
            match ev {
                AgyEvent::SessionUpdate {
                    update: AgySessionUpdate::ConfigUpdate { config_options },
                    ..
                } if !config_options.is_empty() => {
                    open_res.config_options = config_options;
                }
                AgyEvent::SessionUpdate {
                    update: AgySessionUpdate::ModeUpdate { current_mode_id },
                    ..
                } if !current_mode_id.trim().is_empty() => {
                    // V3-09: `session/load` / `session/new` RPC response `modes.currentModeId` is
                    // authoritative over replayed historical mode notifications. Only fall back to
                    // retained `ModeUpdate` when the open response omitted `currentModeId`.
                    if !response_has_current_mode {
                        if let Some(ref mut modes) = open_res.modes {
                            modes.current_mode_id = Some(current_mode_id);
                        } else {
                            open_res.modes = Some(AgyModesState {
                                current_mode_id: Some(current_mode_id),
                                available_modes: Vec::new(),
                            });
                        }
                    }
                }
                other => deferred_events.push(other),
            }
        }

        let sid = open_res.session_id.trim().to_string();
        if sid.is_empty() {
            let _ = client.shutdown(Duration::from_secs(2));
            return Err(HarnessError::new("agy ACP 返回了空的 sessionId"));
        }

        let resume_latency_ms = if is_cold_resume {
            Some(submitted_at.map_or(0, |t| t.elapsed().as_millis() as u64))
        } else {
            None
        };

        let _ = self
            .db
            .update_thread_native_session(local_tid, Some(&sid), now);
        let _ = self.db.append_journal_event(
            Some(local_tid),
            "agy.session.bound",
            &serde_json::json!({
                "native_session_id": sid,
                "cold_resumed": is_cold_resume,
                "resume_latency_ms": resume_latency_ms,
            })
            .to_string(),
            now,
        );
        self.emit(CoreEvent::NativeSessionUpdated {
            thread_id: local_tid.to_string(),
            native_session_id: Some(sid.clone()),
        });

        let (current_model, current_thinking) = self.emit_agy_catalog(
            &open_res.config_options,
            &open_res.available_models,
            open_res.current_model_id.as_deref(),
        );
        if saved_meta
            .as_ref()
            .is_some_and(|m| m.model_id.is_none() && m.thinking_level.is_none())
        {
            self.sync_agy_thread_config_from_options(
                local_tid,
                current_model,
                current_thinking,
                now,
            );
        }

        if let Some(ref modes) = open_res.modes
            && !modes.available_modes.is_empty()
        {
            self.emit(CoreEvent::AgyModesLoaded {
                modes: AgyModeOption::ensure_dangerously_skip_permissions(
                    modes
                        .available_modes
                        .iter()
                        .map(AgyModeEntry::to_mode_option)
                        .collect(),
                ),
            });
        }

        let reported_mode = open_res
            .modes
            .as_ref()
            .and_then(|m| m.current_mode_id.as_deref())
            .map(AgyModeOption::normalize_mode_id)
            .filter(|s| !s.is_empty());
        if let Some(ref mode) = reported_mode {
            client.set_acp_reported_mode(Some(mode));
        }
        let reported_is_default_or_none = reported_mode
            .as_deref()
            .is_none_or(|m| m.eq_ignore_ascii_case(crate::model::AGY_MODE_DEFAULT));

        if let Some(explicit_skip) = skip_permissions_override {
            // Caller (`SetAgySessionMode`) is explicitly transitioning the session mode right
            // after this ensure returns; never re-apply stale persisted mode over the transition.
            if explicit_skip {
                // Switching INTO skip-permissions: if `session/load` carried over a non-default
                // ACP mode (such as `plan`), reset ACP back to `default` so full-access works cleanly.
                let acp_is_plan = client
                    .acp_reported_mode()
                    .as_deref()
                    .map(AgyModeOption::normalize_mode_id)
                    .is_some_and(|m| m.eq_ignore_ascii_case(crate::model::AGY_MODE_PLAN));
                if (!reported_is_default_or_none || acp_is_plan)
                    && !reported_mode
                        .as_deref()
                        .is_some_and(AgyModeOption::is_dangerously_skip_permissions_mode_id)
                {
                    let _ = client.session_set_mode(&sid, crate::model::AGY_MODE_DEFAULT);
                }
            } else if let Some(confirmed) = reported_mode {
                self.agy_current_modes
                    .insert(local_tid.to_string(), confirmed);
            }
        } else if let Some(ref persisted_mode) = saved_mode {
            if AgyModeOption::is_dangerously_skip_permissions_mode_id(persisted_mode) {
                // Case A (WO-026): persisted local `--dangerously-skip-permissions` mode.
                // Never downgrade back to `"default"` when `session/load` / `session/new` reports default.
                if reported_is_default_or_none
                    || reported_mode
                        .as_deref()
                        .is_some_and(AgyModeOption::is_dangerously_skip_permissions_mode_id)
                {
                    let _ = client.session_set_mode(
                        &sid,
                        crate::model::AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS,
                    );
                    let confirmed = crate::model::AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS.to_string();
                    self.agy_current_modes
                        .insert(local_tid.to_string(), confirmed.clone());
                    let _ = self.db.append_journal_event(
                        Some(local_tid),
                        "agy.mode.restored",
                        &serde_json::json!({
                            "mode_id": confirmed,
                            "launched_with_skip_permissions": client.launched_with_skip_permissions(),
                            "reported_mode": reported_mode,
                        })
                        .to_string(),
                        now,
                    );
                    self.emit(CoreEvent::SessionModeUpdated {
                        thread_id: local_tid.to_string(),
                        mode_id: confirmed,
                    });
                } else if let Some(acp_mode) = reported_mode {
                    self.agy_current_modes
                        .insert(local_tid.to_string(), acp_mode.clone());
                    let _ = self
                        .db
                        .update_thread_permission_mode(local_tid, Some(&acp_mode), now);
                    self.emit(CoreEvent::SessionModeUpdated {
                        thread_id: local_tid.to_string(),
                        mode_id: acp_mode,
                    });
                }
            } else if !persisted_mode.eq_ignore_ascii_case(crate::model::AGY_MODE_DEFAULT) {
                // Case B (WO-026): persisted non-default ACP mode (`auto` / `accept-edits` / `plan`).
                // When ACP `session/load` or fresh `session/new` falls back to `"default"` / None,
                // automatically re-apply `session/set_mode` instead of downgrading.
                if reported_is_default_or_none {
                    match client.session_set_mode(&sid, persisted_mode) {
                        Ok(()) => {
                            let confirmed = persisted_mode.clone();
                            self.agy_current_modes
                                .insert(local_tid.to_string(), confirmed.clone());
                            let _ = self.db.append_journal_event(
                                Some(local_tid),
                                "agy.mode.restored",
                                &serde_json::json!({
                                    "mode_id": confirmed,
                                    "reported_mode": reported_mode,
                                })
                                .to_string(),
                                now,
                            );
                            self.emit(CoreEvent::SessionModeUpdated {
                                thread_id: local_tid.to_string(),
                                mode_id: confirmed,
                            });
                        }
                        Err(err) => {
                            let _ = self.db.append_journal_event(
                                Some(local_tid),
                                "agy.mode.restore_failed",
                                &serde_json::json!({
                                    "desired_mode": persisted_mode,
                                    "fallback_mode": reported_mode,
                                    "error": err.message,
                                })
                                .to_string(),
                                now,
                            );
                            if let Some(fallback) = reported_mode {
                                self.agy_current_modes
                                    .insert(local_tid.to_string(), fallback.clone());
                                let _ = self.db.update_thread_permission_mode(
                                    local_tid,
                                    Some(&fallback),
                                    now,
                                );
                                self.emit(CoreEvent::SessionModeUpdated {
                                    thread_id: local_tid.to_string(),
                                    mode_id: fallback,
                                });
                            }
                        }
                    }
                } else if let Some(acp_mode) = reported_mode {
                    // ACP authoritatively reported a specific non-default mode (e.g. external switch).
                    self.agy_current_modes
                        .insert(local_tid.to_string(), acp_mode.clone());
                    if !acp_mode.eq_ignore_ascii_case(persisted_mode) {
                        let _ = self
                            .db
                            .update_thread_permission_mode(local_tid, Some(&acp_mode), now);
                    }
                    self.emit(CoreEvent::SessionModeUpdated {
                        thread_id: local_tid.to_string(),
                        mode_id: acp_mode,
                    });
                }
            } else if let Some(confirmed) = reported_mode {
                // Case C: persisted mode is `"default"`.
                self.agy_current_modes
                    .insert(local_tid.to_string(), confirmed.clone());
                self.emit(CoreEvent::SessionModeUpdated {
                    thread_id: local_tid.to_string(),
                    mode_id: confirmed,
                });
            }
        } else if let Some(confirmed) = reported_mode {
            // Case C: no persisted mode yet.
            self.agy_current_modes
                .insert(local_tid.to_string(), confirmed.clone());
            self.emit(CoreEvent::SessionModeUpdated {
                thread_id: local_tid.to_string(),
                mode_id: confirmed,
            });
        }

        self.agy_config_options
            .insert(local_tid.to_string(), open_res.config_options);
        self.agy_available_models
            .insert(local_tid.to_string(), open_res.available_models);
        self.agy_session_ids
            .insert(local_tid.to_string(), sid.clone());
        self.agy_clients.insert(local_tid.to_string(), client);
        // WO-026 DB-persisted `permission_mode` (`saved_mode`) always takes precedence;
        // only fall back to in-memory `agy_pending_mode_restore` when no DB mode is persisted.
        if let Some(preserved_mode) = self.agy_pending_mode_restore.remove(local_tid)
            && saved_mode.is_none()
        {
            let trimmed_preserved = preserved_mode.trim().to_string();
            let already_same = self
                .agy_current_modes
                .get(local_tid)
                .is_some_and(|m| m.eq_ignore_ascii_case(&trimmed_preserved));
            if !trimmed_preserved.is_empty()
                && !already_same
                && let Some(live_client) = self.agy_clients.get(local_tid)
                && live_client.session_set_mode(&sid, &trimmed_preserved).is_ok()
            {
                self.agy_current_modes
                    .insert(local_tid.to_string(), trimmed_preserved.clone());
                self.emit(CoreEvent::SessionModeUpdated {
                    thread_id: local_tid.to_string(),
                    mode_id: trimmed_preserved,
                });
            }
        }
        self.agy_lifecycles
            .entry(local_tid.to_string())
            .or_default()
            .mark_active();
        self.touch_agy_activity(local_tid);

        self.agy_background_trackers
            .entry(local_tid.to_string())
            .or_default();
        let mut observer = AgyWakeObserver::new();
        let initial_native_status = self.agy_native_reader.read_conversation_status(&sid);
        if is_cold_resume {
            observer.seed_baseline(self.agy_native_reader.as_ref(), &sid);
        } else {
            observer.set_last_native_status(initial_native_status);
        }
        self.agy_wake_observers
            .insert(local_tid.to_string(), observer);
        self.emit_agy_background_status(local_tid, Some(initial_native_status));

        if let Some(latency_ms) = resume_latency_ms {
            self.last_agy_resume_latency_ms = Some(latency_ms);
            self.last_agy_resumed_session_id = Some(sid.clone());
            self.emit_agy_reclaim_report(
                Some(local_tid),
                ReclaimPhase::Idle,
                Vec::new(),
                format!("已通过 session/load 冷续 agy 原会话 {sid}（耗时 {latency_ms} ms）"),
                false,
            );
        }

        // Process preserved control/metadata/interaction events that arrived during `session/load`
        // (and any post-load events already queued) in exact arrival order now that the client
        // and session state are registered.
        for ev in deferred_events {
            self.handle_agy_event(local_tid.to_string(), ev);
        }

        self.sample_and_emit_memory();
        Ok(AgyEnsureOutcome {
            session_id: sid,
            cold_resumed: is_cold_resume,
            resume_latency_ms,
        })
    }

    pub(super) fn apply_agy_config_overrides(
        &mut self,
        local_tid: &str,
        sid: &str,
        desired_model: Option<&str>,
        desired_thinking: Option<ThinkingLevel>,
    ) -> Result<(), HarnessError> {
        if let Some(mid) = desired_model {
            let trimmed_mid = mid.trim();
            if !trimmed_mid.is_empty() {
                let current_opts = self
                    .agy_config_options
                    .get(local_tid)
                    .cloned()
                    .unwrap_or_default();
                let available: Vec<&str> = current_opts
                    .iter()
                    .find(|o| o.category.as_deref() == Some("model") || o.id == "model")
                    .map(|o| o.options.iter().map(|c| c.value.as_str()).collect())
                    .unwrap_or_default();
                // Cold-resumed (`session/load`) or not-yet-populated ACP sessions may omit the
                // model catalog (`available.is_empty()`); safely skip preflight and keep the
                // resumed session's active model instead of blocking dispatch.
                if !available.is_empty() {
                    let Some((cfg_id, target_val)) =
                        resolve_agy_model_config_target(&current_opts, trimmed_mid)
                    else {
                        return Err(HarnessError::new(format!(
                            "agy 当前会话不支持模型 '{trimmed_mid}'（可用列表：[{}]）",
                            available.join(", ")
                        )));
                    };
                    let already_selected = current_opts
                        .iter()
                        .find(|o| o.id == cfg_id)
                        .is_some_and(|o| o.current_value == target_val);
                    if !already_selected {
                        let Some(client) = self.agy_clients.get(local_tid) else {
                            return Err(HarnessError::new("agy ACP 会话进程未就绪，无法切换模型"));
                        };
                        let updated =
                            client.session_set_config_option(sid, &cfg_id, &target_val)?;
                        if !updated.is_empty() {
                            let avail = self
                                .agy_available_models
                                .get(local_tid)
                                .cloned()
                                .unwrap_or_default();
                            self.agy_config_options
                                .insert(local_tid.to_string(), updated.clone());
                            let _ = self.emit_agy_catalog(&updated, &avail, Some(&target_val));
                        }
                    }
                }
            }
        }
        if let Some(level) = desired_thinking {
            let current_opts = self
                .agy_config_options
                .get(local_tid)
                .cloned()
                .unwrap_or_default();
            let available: Vec<&str> = current_opts
                .iter()
                .find(|o| {
                    o.id == "thought_level" || o.category.as_deref() == Some("thought_level")
                })
                .map(|o| o.options.iter().map(|c| c.value.as_str()).collect())
                .unwrap_or_default();
            // Skip preflight when ACP has not reported `thought_level` options (e.g. cold resume).
            if !available.is_empty() {
                let Some((cfg_id, target_val)) =
                    resolve_agy_thought_level_target(&current_opts, level)
                else {
                    return Err(HarnessError::new(format!(
                        "agy 当前会话不支持思考档位 '{}'（可用列表：[{}]）",
                        level.code(),
                        available.join(", ")
                    )));
                };
                let already_selected = current_opts
                    .iter()
                    .find(|o| o.id == cfg_id)
                    .is_some_and(|o| o.current_value.eq_ignore_ascii_case(&target_val));
                if !already_selected {
                    let Some(client) = self.agy_clients.get(local_tid) else {
                        return Err(HarnessError::new("agy ACP 会话进程未就绪，无法切换思考档位"));
                    };
                    let updated = client.session_set_config_option(sid, &cfg_id, &target_val)?;
                    if !updated.is_empty() {
                        let avail = self
                            .agy_available_models
                            .get(local_tid)
                            .cloned()
                            .unwrap_or_default();
                        self.agy_config_options
                            .insert(local_tid.to_string(), updated.clone());
                        let _ = self.emit_agy_catalog(&updated, &avail, None);
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn is_compact_slash_prompt(content: &str) -> bool {
        content
            .split_whitespace()
            .next()
            .is_some_and(|first| first.eq_ignore_ascii_case("/compact"))
    }

    pub(super) fn dispatch_agy_prompt(
        &mut self,
        thread: &ThreadSummary,
        content: &str,
        images: Vec<ImageAttachment>,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        submitted_at: Instant,
    ) {
        if self.agy_factory.is_none() {
            return;
        }
        let now = unix_epoch_ms();
        if content.trim().is_empty() && images.is_empty() {
            self.emit(CoreEvent::Error {
                operation: "AgySubmitPrompt".into(),
                message: "agy prompt 不能为空（既无正文也无图片附件）".to_string(),
            });
            return;
        }
        self.touch_agy_activity(&thread.id);
        if let Some(observer) = self.agy_wake_observers.get_mut(&thread.id) {
            observer.cancel_expected_wake();
        }

        // Mid-turn concurrent steering (`M3-01`): ACP supports issuing another `session/prompt`
        // while an earlier prompt is still active on the same session.
        let effective_content =
            self.apply_worktree_forbid_prompt_prefix(&thread.id, &thread.workspace_id, content);
        if self.active_agy_turns.contains_key(&thread.id)
            && let (Some(client), Some(sid)) = (
                self.agy_clients.get(&thread.id),
                self.agy_session_ids.get(&thread.id).cloned(),
            )
        {
            let agy_images_res: Result<Vec<AgyImageBlock>, HarnessError> = if images.is_empty() {
                Ok(Vec::new())
            } else {
                let effective_model = model_id.clone().or_else(|| thread.model_id.clone());
                let prompt_cap = self
                    .agy_prompt_image_support
                    .get(&thread.id)
                    .copied()
                    .flatten();
                let cfg_opts = self
                    .agy_config_options
                    .get(&thread.id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let avail = self
                    .agy_available_models
                    .get(&thread.id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                validate_agy_supports_images(
                    prompt_cap,
                    cfg_opts,
                    avail,
                    effective_model.as_deref(),
                )
                .and_then(|()| encode_validated_images_base64(self.db.attachments_dir(), &images))
                .map(|pairs| {
                    pairs
                        .into_iter()
                        .map(|(mime_type, data_base64)| AgyImageBlock {
                            mime_type,
                            data_base64,
                        })
                        .collect()
                })
            };
            let agy_images = match agy_images_res {
                Ok(imgs) => imgs,
                Err(err) => {
                    self.persist_and_emit_notice(
                        &thread.id,
                        "agy-err",
                        format!("agy 图像引导被拒绝：{}", err.message),
                        now,
                    );
                    self.emit(CoreEvent::Error {
                        operation: "AgySteer".into(),
                        message: err.message,
                    });
                    return;
                }
            };
            match client.session_prompt_with_images_async(&sid, &effective_content, &agy_images) {
                Ok(req_id) => {
                    self.touch_agy_activity(&thread.id);
                    self.record_child_turn_activity(&thread.id);
                    if let Some(turn) = self.active_agy_turns.get_mut(&thread.id) {
                        turn.in_flight_prompt_ids.insert(req_id);
                        turn.active_text_item_id = None;
                        turn.active_text_message_id = None;
                        turn.last_persisted_text_item_id = None;
                        turn.in_flight_text.clear();
                        turn.active_thought_item_id = None;
                        turn.in_flight_thought.clear();
                        if Self::is_compact_slash_prompt(content) {
                            turn.prompt_is_compact = true;
                        }
                    }
                    let _ = self.db.append_journal_event(
                        Some(&thread.id),
                        "agy.turn.steered",
                        &serde_json::json!({
                            "session_id": sid,
                            "request_id": req_id,
                        })
                        .to_string(),
                        now,
                    );
                    self.update_agy_running_action_summary(
                        &thread.id,
                        "已向 agy 运行中回合注入并发引导…".to_string(),
                        now,
                    );
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: "AgySteer".into(),
                        message: err.message,
                    });
                }
            }
            return;
        }

        let setup_res: Result<(String, i64, Option<String>), (HarnessError, bool)> = (|| {
            let ensure = self
                .ensure_agy_client_for_thread(
                    &thread.id,
                    &thread.workspace_id,
                    Some(submitted_at),
                    now,
                )
                .map_err(|err| (err, false))?;
            let sid = ensure.session_id;
            let _ = (ensure.cold_resumed, ensure.resume_latency_ms);
            let refreshed_meta = self
                .db
                .get_thread_metadata(&thread.id, now)
                .ok()
                .flatten();
            let effective_model = model_id
                .clone()
                .or_else(|| refreshed_meta.as_ref().and_then(|m| m.model_id.clone()))
                .or_else(|| thread.model_id.clone());
            let effective_thinking = thinking_level
                .or_else(|| refreshed_meta.as_ref().and_then(|m| m.thinking_level))
                .or(thread.thinking_level);

            self.apply_agy_config_overrides(
                &thread.id,
                &sid,
                effective_model.as_deref(),
                effective_thinking,
            )
            .map_err(|err| (err, false))?;

            let agy_images: Vec<AgyImageBlock> = if images.is_empty() {
                Vec::new()
            } else {
                let prompt_cap = self
                    .agy_prompt_image_support
                    .get(&thread.id)
                    .copied()
                    .flatten();
                let cfg_opts = self
                    .agy_config_options
                    .get(&thread.id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let avail = self
                    .agy_available_models
                    .get(&thread.id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                validate_agy_supports_images(
                    prompt_cap,
                    cfg_opts,
                    avail,
                    effective_model.as_deref(),
                )
                .map_err(|err| (err, false))?;
                encode_validated_images_base64(self.db.attachments_dir(), &images)
                    .map_err(|err| (err, false))?
                    .into_iter()
                    .map(|(mime_type, data_base64)| AgyImageBlock {
                        mime_type,
                        data_base64,
                    })
                    .collect()
            };

            let client = self
                .agy_clients
                .get(&thread.id)
                .ok_or_else(|| (HarnessError::new("agy ACP 会话进程未就绪"), false))?;
            if let Some(wake) = self.in_flight_watch_wakes.get_mut(&thread.id) {
                wake.dispatch_attempted = true;
            }
            let executed_model_id = effective_model.clone().or_else(|| {
                self.db
                    .get_thread_metadata(&thread.id, now)
                    .ok()
                    .flatten()
                    .and_then(|m| m.model_id)
            });
            let req_id = client
                .session_prompt_with_images_async(&sid, &effective_content, &agy_images)
                .map_err(|err| (err, true))?;
            Ok((sid, req_id, executed_model_id))
        })();

        match setup_res {
            Ok((sid, req_id, executed_model_id)) => {
                let mut in_flight_prompt_ids = HashSet::new();
                in_flight_prompt_ids.insert(req_id);
                let metrics = TurnMetrics {
                    elapsed_secs: Some(0),
                    context_used_tokens: thread.turn_metrics.context_used_tokens,
                    context_window_tokens: thread.turn_metrics.context_window_tokens,
                };
                let initial_summary = "agy 正在思考与执行…".to_string();
                self.active_agy_turns.insert(
                    thread.id.clone(),
                    ActiveAgyTurn {
                        in_flight_prompt_ids,
                        executed_model_id,
                        started_at: Instant::now(),
                        first_output_at: None,
                        last_elapsed_secs: 0,
                        last_action_summary: initial_summary.clone(),
                        turn_metrics: metrics.clone(),
                        active_text_item_id: None,
                        active_text_message_id: None,
                        last_persisted_text_item_id: None,
                        in_flight_text: String::new(),
                        active_thought_item_id: None,
                        in_flight_thought: String::new(),
                        tools_by_wire_id: HashMap::new(),
                        confirmed_file_changes: Vec::new(),
                        prompt_is_compact: Self::is_compact_slash_prompt(content),
                        emitted_assistant_text: false,
                    },
                );
                self.record_child_turn_activity(&thread.id);
                let has_pending_interactions = self
                    .pending_agy_interactions
                    .values()
                    .any(|p| p.local_thread_id == thread.id);
                let running = if has_pending_interactions {
                    ThreadRunState::NeedsAttention
                } else {
                    ThreadRunState::Running {
                        action_summary: initial_summary,
                    }
                };
                let _ = self
                    .db
                    .update_thread_state_and_metrics(&thread.id, &running, &metrics, now);
                let acceptance = NativeAcceptanceEvidence::Agy {
                    session_id: sid,
                    prompt_rpc_id: req_id,
                };
                self.complete_in_flight_watch_wake_delivered(&thread.id, &acceptance, now);
                self.record_delegation_accepted_for_child(&thread.id, acceptance, now);
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: thread.id.clone(),
                    state: running,
                    turn_metrics: metrics,
                });
            }
            Err((err, attempted)) => {
                self.clear_child_turn_activity(&thread.id);
                self.on_long_session_compaction_finished(&thread.id, false, now);
                let idle = ThreadRunState::Idle;
                let _ = self.db.update_thread_state_and_metrics(
                    &thread.id,
                    &idle,
                    &thread.turn_metrics,
                    now,
                );
                let watch_failure_action = if attempted && is_unknown_acceptance_transport_error(&err) {
                    self.fail_in_flight_watch_wake_undeliverable(&thread.id, &err.message, now);
                    WatchWakeFailureAction::NotAWatchWake
                } else {
                    self.revert_in_flight_watch_wake_to_pending(&thread.id, &err.message, now)
                };
                self.record_delegation_terminal_for_child(
                    &thread.id,
                    DelegationPhase::Failed,
                    Some(&err.message),
                    now,
                );
                self.on_target_thread_terminal(
                    &thread.id,
                    WatchTerminalOutcome::Failed,
                    Some(&err.message),
                    now,
                );
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: thread.id.clone(),
                    state: idle,
                    turn_metrics: thread.turn_metrics.clone(),
                });
                if watch_failure_action == WatchWakeFailureAction::NotAWatchWake {
                    self.persist_and_emit_notice(
                        &thread.id,
                        "agy-err",
                        format!("agy 启动/派发失败：{}", err.message),
                        now,
                    );
                }
                self.emit(CoreEvent::Error {
                    operation: "AgySubmitPrompt".into(),
                    message: err.message,
                });
            }
        }
    }

    pub(super) fn update_agy_running_action_summary(&mut self, local_tid: &str, summary: String, now: i64) {
        let trimmed = summary.trim();
        if trimmed.is_empty() {
            return;
        }
        if self
            .pending_agy_interactions
            .values()
            .any(|p| p.local_thread_id == local_tid)
        {
            return;
        }
        let metrics = if let Some(turn) = self.active_agy_turns.get_mut(local_tid) {
            if turn.last_action_summary == trimmed {
                return;
            }
            turn.last_action_summary = trimmed.to_string();
            turn.turn_metrics.clone()
        } else {
            self.db
                .get_thread_metadata(local_tid, now)
                .ok()
                .flatten()
                .map(|m| m.turn_metrics)
                .unwrap_or_else(TurnMetrics::empty)
        };
        let state = ThreadRunState::Running {
            action_summary: trimmed.to_string(),
        };
        let _ = self
            .db
            .update_thread_state_and_metrics(local_tid, &state, &metrics, now);
        self.emit(CoreEvent::ThreadStateUpdated {
            thread_id: local_tid.to_string(),
            state,
            turn_metrics: metrics,
        });
    }

    pub(super) fn flush_agy_thought_block(&mut self, local_tid: &str, now: i64) {
        let pending = self.active_agy_turns.get_mut(local_tid).and_then(|turn| {
            let item_id = turn.active_thought_item_id.take()?;
            let text = std::mem::take(&mut turn.in_flight_thought);
            (!text.trim().is_empty()).then_some((item_id, text))
        });
        if let Some((item_id, text)) = pending {
            let rec = ToolCallRecord {
                id: item_id,
                category: ToolCategory::Agent,
                tool_name: "reasoning".to_string(),
                summary: "agy 思考过程".to_string(),
                status: ToolStatus::Succeeded,
                line_count: Some(text.lines().count()),
                duration_ms: None,
                payload: ToolPayload::Text { detail: text },
                expanded: false,
            };
            let item = TranscriptItem::tool_call(rec);
            if let Ok((seq_item, blob_meta)) = self.db.upsert_transcript_item(local_tid, &item, now)
            {
                if let Some(meta) = blob_meta {
                    self.emit(CoreEvent::PayloadBlobStored { meta });
                }
                self.emit(CoreEvent::TranscriptItemUpserted {
                    thread_id: local_tid.to_string(),
                    item: seq_item,
                });
            }
        }
    }

    pub(super) fn flush_agy_text_block(&mut self, local_tid: &str, now: i64) {
        let pending = self.active_agy_turns.get_mut(local_tid).and_then(|turn| {
            let item_id = turn.active_text_item_id.take()?;
            let native_message_id = turn.active_text_message_id.take();
            let text = std::mem::take(&mut turn.in_flight_text);
            (!text.is_empty()).then_some((item_id, native_message_id, text))
        });
        if let Some((item_id, native_message_id, text)) = pending {
            let has_visible_text = !text.trim().is_empty();
            let ts = crate::store::format_transcript_timestamp_label(now, now);
            let item = TranscriptItem::assistant(item_id.clone(), text, ts, false);
            if let Ok((seq_item, _)) = self.db.upsert_transcript_item(local_tid, &item, now) {
                if let Some(msg_id) = native_message_id.as_deref() {
                    let _ = self.db.set_transcript_item_native_message_id(
                        local_tid, &item_id, msg_id,
                    );
                }
                if let Some(turn) = self.active_agy_turns.get_mut(local_tid) {
                    turn.last_persisted_text_item_id = Some(item_id);
                    if has_visible_text {
                        turn.emitted_assistant_text = true;
                    }
                }
                self.emit(CoreEvent::TranscriptItemUpserted {
                    thread_id: local_tid.to_string(),
                    item: seq_item,
                });
            }
        }
    }

    pub(super) fn is_stale_agy_stream_event(&self, local_tid: &str) -> bool {
        !self.active_agy_turns.contains_key(local_tid)
            && self
                .agy_aborted_prompt_ids
                .get(local_tid)
                .is_some_and(|ids| !ids.is_empty())
    }

    pub(super) fn handle_agy_disconnect(
        &mut self,
        local_tid: String,
        reason: String,
        recent_stderr: Vec<String>,
        now: i64,
    ) {
        self.session_credentials
            .revoke_for_thread(&local_tid, Some(HarnessKind::Agy));
        if let Some(mut client) = self.agy_clients.remove(&local_tid) {
            client.clear_pending_server_requests();
            let _ = client.shutdown(Duration::from_secs(2));
        }
        self.agy_session_ids.remove(&local_tid);
        self.on_long_session_compaction_finished(&local_tid, false, now);
        self.agy_config_options.remove(&local_tid);
        self.agy_available_models.remove(&local_tid);
        self.agy_prompt_image_support.remove(&local_tid);
        self.agy_current_modes.remove(&local_tid);
        self.agy_aborted_prompt_ids.remove(&local_tid);
        self.agy_last_activity_at.remove(&local_tid);
        self.agy_auto_reclaim_blocked_kinds.remove(&local_tid);
        self.agy_background_trackers.remove(&local_tid);
        self.agy_inflight_tools_by_wire_id.remove(&local_tid);
        self.agy_wake_observers.remove(&local_tid);
        if let Some(lifecycle) = self.agy_lifecycles.get_mut(&local_tid) {
            lifecycle.mark_stopped();
        }
        self.flush_agy_thought_block(&local_tid, now);
        self.flush_agy_text_block(&local_tid, now);
        let turn_opt = self.active_agy_turns.remove(&local_tid);
        self.clear_child_turn_activity(&local_tid);
        let had_active_agy_turn = turn_opt.is_some();
        self.handle_in_flight_watch_wake_on_disconnect(&local_tid, "agy", &reason, now);
        self.pending_agy_interactions
            .retain(|_, p| p.local_thread_id != local_tid);

        let settled_ids =
            self.settle_thread_pending_interactions(&local_tid, "已随 agy 进程断开结清", now);
        self.settle_running_tools_for_thread(&local_tid, now);

        let metrics = turn_opt
            .map(|t| t.turn_metrics)
            .or_else(|| {
                self.db
                    .get_thread_metadata(&local_tid, now)
                    .ok()
                    .flatten()
                    .map(|t| t.turn_metrics)
            })
            .unwrap_or_else(TurnMetrics::empty);
        let _ = self.db.update_thread_state_and_metrics(
            &local_tid,
            &ThreadRunState::Idle,
            &metrics,
            now,
        );
        self.emit(CoreEvent::ThreadStateUpdated {
            thread_id: local_tid.clone(),
            state: ThreadRunState::Idle,
            turn_metrics: metrics,
        });

        let suffix = if recent_stderr.is_empty() {
            String::new()
        } else {
            format!("（{}）", recent_stderr.join(" ; "))
        };
        let settled_note = if settled_ids.is_empty() {
            String::new()
        } else {
            format!("，已自动结清 {} 项挂起交互", settled_ids.len())
        };
        let _ = self.db.append_journal_event(
            Some(&local_tid),
            "agy.transport.closed",
            &serde_json::json!({
                "reason": reason,
                "settled_interactions": settled_ids.len(),
            })
            .to_string(),
            now,
        );
        self.persist_and_emit_notice(
            &local_tid,
            "agy-disconnected",
            format!("agy ACP 进程已退出：{reason}{suffix}{settled_note}"),
            now,
        );
        self.emit_agy_background_status(&local_tid, Some(AgyNativeStatus::Idle));
        if had_active_agy_turn {
            self.record_delegation_terminal_for_child(
                &local_tid,
                DelegationPhase::Failed,
                Some(&reason),
                now,
            );
            self.on_target_thread_terminal(
                &local_tid,
                WatchTerminalOutcome::Failed,
                Some(&reason),
                now,
            );
        }
        self.sample_and_emit_memory();
        self.emit_agy_reclaim_report(
            Some(&local_tid),
            ReclaimPhase::Idle,
            Vec::new(),
            "agy ACP 进程已退出".to_string(),
            false,
        );
    }

    fn agy_tool_fallback_cwd(&self, local_tid: &str, now: i64) -> Option<String> {
        self.db
            .get_thread_working_dir(local_tid)
            .ok()
            .flatten()
            .or_else(|| {
                self.db
                    .get_thread_metadata(local_tid, now)
                    .ok()
                    .flatten()
                    .and_then(|m| self.db.get_project_path(&m.workspace_id).ok().flatten())
            })
    }

    fn agy_tool_item_id(&self, local_tid: &str, wire_id: &str) -> Option<String> {
        self.agy_inflight_tools_by_wire_id
            .get(local_tid)
            .and_then(|tools| tools.get(wire_id))
            .or_else(|| {
                self.active_agy_turns
                    .get(local_tid)?
                    .tools_by_wire_id
                    .get(wire_id)
            })
            .map(|state| state.item_id.clone())
    }

    fn persist_agy_tool_card(&mut self, local_tid: &str, record: ToolCallRecord, now: i64) {
        let item = TranscriptItem::tool_call(record);
        if let Ok((seq_item, blob_meta)) = self.db.upsert_transcript_item(local_tid, &item, now) {
            if let Some(meta) = blob_meta {
                self.emit(CoreEvent::PayloadBlobStored { meta });
            }
            self.emit(CoreEvent::TranscriptItemUpserted {
                thread_id: local_tid.to_string(),
                item: seq_item,
            });
        }
    }

    fn agy_tool_is_tracked(&self, local_tid: &str, item_id: &str) -> bool {
        self.agy_background_trackers
            .get(local_tid)
            .is_some_and(|tracker| {
                tracker
                    .active_tasks()
                    .values()
                    .any(|task| task.tool_item_id == item_id)
                    || tracker
                        .running_subagents()
                        .values()
                        .any(|sub| sub.tool_item_id == item_id)
            })
    }

    fn forget_tracked_agy_tool(&mut self, local_tid: &str, item_id: &str) {
        if let Some(tools) = self.agy_inflight_tools_by_wire_id.get_mut(local_tid) {
            tools.retain(|_, state| state.item_id != item_id);
            if tools.is_empty() {
                self.agy_inflight_tools_by_wire_id.remove(local_tid);
            }
        }
    }

    fn settle_idle_agy_tools(&mut self, local_tid: &str, now: i64) {
        let Some(tools) = self.agy_inflight_tools_by_wire_id.remove(local_tid) else {
            return;
        };
        let fallback_cwd = self.agy_tool_fallback_cwd(local_tid, now);
        for state in tools.into_values() {
            let (mut record, _) = build_agy_tool_call_record(
                &state.item_id,
                &state.update,
                fallback_cwd.as_deref(),
                Some(state.started_at.elapsed().as_millis() as u64),
            );
            // Idle confirms completion, but supplies neither an exit code nor a confirmed diff.
            record.status = ToolStatus::Succeeded;
            self.persist_agy_tool_card(local_tid, record, now);
        }
    }

    pub(super) fn settle_agy_detached_task_card(
        &mut self,
        local_tid: &str,
        tracked: &TrackedBackgroundTask,
        status: ToolStatus,
        exit_code: Option<i32>,
        final_output: String,
        now: i64,
    ) {
        let duration_ms = Some(tracked.started_at.elapsed().as_millis() as u64);
        let line_count = (!final_output.is_empty()).then(|| final_output.lines().count());
        let record = if tracked.is_command {
            ToolCallRecord {
                id: tracked.tool_item_id.clone(),
                category: ToolCategory::Exec,
                tool_name: tracked.tool_name.clone(),
                summary: tracked.summary.clone(),
                status,
                line_count,
                duration_ms,
                payload: ToolPayload::Command {
                    command: tracked
                        .command
                        .clone()
                        .unwrap_or_else(|| tracked.summary.clone()),
                    output: final_output,
                    exit_code,
                    cwd: tracked.cwd.clone(),
                },
                expanded: false,
            }
        } else {
            ToolCallRecord {
                id: tracked.tool_item_id.clone(),
                category: ToolCategory::Agent,
                tool_name: tracked.tool_name.clone(),
                summary: tracked.summary.clone(),
                status,
                line_count,
                duration_ms,
                payload: ToolPayload::Text {
                    detail: final_output,
                },
                expanded: false,
            }
        };
        self.forget_tracked_agy_tool(local_tid, &record.id);
        self.persist_agy_tool_card(local_tid, record, now);
    }

    pub(super) fn settle_agy_subagent_card(
        &mut self,
        local_tid: &str,
        sub: &TrackedSubagent,
        succeeded: bool,
        detail: String,
        now: i64,
    ) {
        let duration_ms = Some(sub.started_at.elapsed().as_millis() as u64);
        let record = ToolCallRecord {
            id: sub.tool_item_id.clone(),
            category: ToolCategory::Agent,
            tool_name: "invoke_subagent".to_string(),
            summary: sub.description.clone(),
            status: if succeeded {
                ToolStatus::Succeeded
            } else {
                ToolStatus::Failed
            },
            line_count: (!detail.is_empty()).then(|| detail.lines().count()),
            duration_ms,
            payload: ToolPayload::Text { detail },
            expanded: false,
        };
        self.forget_tracked_agy_tool(local_tid, &record.id);
        self.persist_agy_tool_card(local_tid, record, now);
    }

    pub(super) fn should_auto_answer_agy_permission(&self, local_tid: &str) -> bool {
        let Some(client) = self.agy_clients.get(local_tid) else {
            return false;
        };
        if !client.launched_with_skip_permissions() {
            return false;
        }
        let persisted_is_skip = self
            .db
            .get_thread_permission_mode(local_tid)
            .ok()
            .flatten()
            .map(|m| AgyModeOption::normalize_mode_id(&m))
            .is_some_and(|m| AgyModeOption::is_dangerously_skip_permissions_mode_id(&m));
        if !persisted_is_skip {
            return false;
        }
        let acp_is_plan = client
            .acp_reported_mode()
            .as_deref()
            .map(AgyModeOption::normalize_mode_id)
            .is_some_and(|m| m.eq_ignore_ascii_case(crate::model::AGY_MODE_PLAN));
        if acp_is_plan {
            return false;
        }
        let memory_is_plan = self
            .agy_current_modes
            .get(local_tid)
            .is_some_and(|m| m.eq_ignore_ascii_case(crate::model::AGY_MODE_PLAN));
        !memory_is_plan
    }

    pub(super) fn handle_agy_event(&mut self, local_tid: String, event: AgyEvent) {
        let now = unix_epoch_ms();
        match event {
            AgyEvent::SessionUpdate { update, .. } => match update {
                AgySessionUpdate::UserText { .. } => {}
                AgySessionUpdate::AgentThought { text, .. } => {
                    if text.is_empty() || self.is_stale_agy_stream_event(&local_tid) {
                        return;
                    }
                    self.touch_agy_activity(&local_tid);
                    // Idle ACP output after foreground turn ended -> arm wake observer to sync
                    // committed autonomous wake turn from native storage without duplicating chunks.
                    if !self.active_agy_turns.contains_key(&local_tid) {
                        if !text.trim().is_empty() {
                            self.agy_wake_observers
                                .entry(local_tid.clone())
                                .or_default()
                                .observe_activity(self.agy_wake_expect_timeout, Instant::now());
                            self.emit_agy_background_status(&local_tid, None);
                        }
                        return;
                    }
                    self.record_child_turn_activity(&local_tid);
                    let fallback_id = if self
                        .active_agy_turns
                        .get(&local_tid)
                        .and_then(|t| t.active_thought_item_id.as_ref())
                        .is_none()
                    {
                        Some(self.next_notice_id("agy-thought"))
                    } else {
                        None
                    };
                    let (item_id, latest_summary) =
                        if let Some(turn) = self.active_agy_turns.get_mut(&local_tid) {
                            if turn.first_output_at.is_none() && !text.is_empty() {
                                turn.first_output_at = Some(Instant::now());
                            }
                            let id = match turn.active_thought_item_id {
                                Some(ref id) => id.clone(),
                                None => {
                                    let new_id = fallback_id.expect("allocated thought id");
                                    turn.active_thought_item_id = Some(new_id.clone());
                                    new_id
                                }
                            };
                            turn.in_flight_thought.push_str(&text);
                            let summary = turn
                                .in_flight_thought
                                .lines()
                                .rev()
                                .find(|l| !l.trim().is_empty())
                                .map(|l| format!("思考：{}", l.trim()));
                            (id, summary)
                        } else {
                            let id = fallback_id.unwrap_or_else(|| self.next_notice_id("agy-thought"));
                            let summary = (!text.trim().is_empty())
                                .then(|| format!("思考：{}", text.trim()));
                            (id, summary)
                        };
                    if let Some(summary) = latest_summary {
                        self.update_agy_running_action_summary(&local_tid, summary, now);
                    }
                    self.emit(CoreEvent::ReasoningDelta {
                        thread_id: local_tid,
                        item_id,
                        delta: text,
                        is_summary: false,
                    });
                }
                AgySessionUpdate::AgentText { text, message_id } => {
                    if text.is_empty() || self.is_stale_agy_stream_event(&local_tid) {
                        return;
                    }
                    self.touch_agy_activity(&local_tid);
                    if !self.active_agy_turns.contains_key(&local_tid) {
                        if !text.trim().is_empty() {
                            self.agy_wake_observers
                                .entry(local_tid.clone())
                                .or_default()
                                .observe_activity(self.agy_wake_expect_timeout, Instant::now());
                            self.emit_agy_background_status(&local_tid, None);
                        }
                        return;
                    }
                    self.record_child_turn_activity(&local_tid);
                    self.flush_agy_thought_block(&local_tid, now);
                    let split_by_message_id = match (
                        self.active_agy_turns
                            .get(&local_tid)
                            .and_then(|t| t.active_text_message_id.as_deref()),
                        message_id.as_deref(),
                    ) {
                        (Some(prev), Some(next)) => prev != next,
                        _ => false,
                    };
                    if split_by_message_id {
                        self.flush_agy_text_block(&local_tid, now);
                    }
                    let fallback_id = if self
                        .active_agy_turns
                        .get(&local_tid)
                        .and_then(|t| t.active_text_item_id.as_ref())
                        .is_none()
                    {
                        Some(self.next_notice_id("agy-msg"))
                    } else {
                        None
                    };
                    let item_id = if let Some(turn) = self.active_agy_turns.get_mut(&local_tid) {
                        if turn.first_output_at.is_none() && !text.is_empty() {
                            turn.first_output_at = Some(Instant::now());
                        }
                        let id = match turn.active_text_item_id {
                            Some(ref id) => id.clone(),
                            None => {
                                let new_id = fallback_id.expect("allocated msg id");
                                turn.active_text_item_id = Some(new_id.clone());
                                new_id
                            }
                        };
                        if let Some(msg_id) = message_id {
                            turn.active_text_message_id = Some(msg_id);
                        }
                        turn.in_flight_text.push_str(&text);
                        id
                    } else {
                        fallback_id.unwrap_or_else(|| self.next_notice_id("agy-msg"))
                    };
                    self.emit(CoreEvent::StreamTextDelta {
                        thread_id: local_tid,
                        item_id,
                        delta: text,
                    });
                }
                AgySessionUpdate::ToolCall(incoming) | AgySessionUpdate::ToolUpdate(incoming) => {
                    if self.is_stale_agy_stream_event(&local_tid) {
                        return;
                    }
                    self.touch_agy_activity(&local_tid);
                    if self.active_agy_turns.contains_key(&local_tid) {
                        self.record_child_turn_activity(&local_tid);
                    }

                    // V3-12: Real `agy.EXE v1.5.30` emits `update_steps` as `tool_call`/`tool_call_update`.
                    // Project it as a single overwritten plan snapshot without spawning transcript
                    // tool bubbles or arming background/wake Gate-4 blockers.
                    let is_plan_tool = is_agy_plan_tool_call(&incoming)
                        || self
                            .active_agy_turns
                            .get(&local_tid)
                            .and_then(|t| t.tools_by_wire_id.get(&incoming.tool_call_id))
                            .is_some_and(|st| is_agy_plan_tool_call(&st.update));
                    if is_plan_tool {
                        let merged_plan_tool =
                            if let Some(turn) = self.active_agy_turns.get_mut(&local_tid) {
                                if let Some(existing) =
                                    turn.tools_by_wire_id.get_mut(&incoming.tool_call_id)
                                {
                                    existing.update.merge_from(incoming);
                                    existing.update.clone()
                                } else {
                                    let wire_id = incoming.tool_call_id.clone();
                                    let state = ActiveAgyToolState {
                                        item_id: String::new(),
                                        update: incoming.clone(),
                                        started_at: Instant::now(),
                                    };
                                    turn.tools_by_wire_id.insert(wire_id, state);
                                    incoming
                                }
                            } else {
                                incoming
                            };
                        if let Some(entries) = extract_agy_plan_from_tool_call(&merged_plan_tool) {
                            self.emit(CoreEvent::AgyPlanUpdated {
                                thread_id: local_tid,
                                plan: AgyPlanSnapshot { entries },
                            });
                        }
                        return;
                    }

                    if !self.active_agy_turns.contains_key(&local_tid) {
                        self.agy_wake_observers
                            .entry(local_tid.clone())
                            .or_default()
                            .observe_activity(self.agy_wake_expect_timeout, Instant::now());
                    }
                    self.flush_agy_thought_block(&local_tid, now);
                    self.flush_agy_text_block(&local_tid, now);

                    let wire_id = incoming.tool_call_id.clone();
                    let fallback_cwd = self.agy_tool_fallback_cwd(&local_tid, now);
                    let previous = self
                        .agy_inflight_tools_by_wire_id
                        .get_mut(&local_tid)
                        .and_then(|tools| tools.remove(&wire_id))
                        .or_else(|| {
                            self.active_agy_turns
                                .get_mut(&local_tid)?
                                .tools_by_wire_id
                                .remove(&wire_id)
                        });
                    let state = if let Some(mut existing) = previous {
                        existing.update.merge_from(incoming);
                        existing
                    } else {
                        ActiveAgyToolState {
                            item_id: self.next_notice_id("agy-tool"),
                            update: incoming,
                            started_at: Instant::now(),
                        }
                    };
                    let merged_update = &state.update;
                    let duration_ms = (!merged_update.tool_status().is_running())
                        .then(|| state.started_at.elapsed().as_millis() as u64);
                    let (mut record, confirmed_changes) = build_agy_tool_call_record(
                        &state.item_id,
                        merged_update,
                        fallback_cwd.as_deref(),
                        duration_ms,
                    );

                    // M3-03: Detect finite detached background tasks, `manage_task(kill)`,
                    // `invoke_subagent`, and `manage_subagents(kill)` on completed tools.
                    let output_text = extract_tool_output_text(
                        merged_update.raw_output.as_ref(),
                        &merged_update.content,
                    );
                    let native_sid = self.agy_session_ids.get(&local_tid).cloned();
                    let tool_succeeded = merged_update.tool_status().is_succeeded();
                    let tool_failed = merged_update.tool_status() == ToolStatus::Failed;

                    if tool_succeeded
                        && let Some(detected) = detect_agy_background_task(
                            merged_update.display_name(),
                            merged_update.kind.as_deref(),
                            merged_update.args.as_ref(),
                            &output_text,
                            native_sid.as_deref(),
                        )
                    {
                        let (is_command, command, cwd) = match &record.payload {
                            ToolPayload::Command { command, cwd, .. } => {
                                (true, Some(command.clone()), cwd.clone())
                            }
                            _ => (false, None, fallback_cwd.clone()),
                        };
                        let tracked = TrackedBackgroundTask {
                            task_id: detected.task_id.clone(),
                            task_number: detected.task_number.clone(),
                            tool_item_id: record.id.clone(),
                            tool_name: record.tool_name.clone(),
                            summary: record.summary.clone(),
                            command,
                            cwd,
                            is_command,
                            log_offset: 0,
                            accumulated_output: output_text.clone(),
                            started_at: state.started_at,
                        };
                        if self
                            .agy_background_trackers
                            .entry(local_tid.clone())
                            .or_default()
                            .track_task(tracked)
                        {
                            let _ = self.db.append_journal_event(
                                Some(&local_tid),
                                "agy.background_task.tracked",
                                &serde_json::json!({
                                    "task_id": detected.task_id,
                                    "task_number": detected.task_number,
                                    "tool_item_id": record.id,
                                })
                                .to_string(),
                                now,
                            );
                            self.emit_agy_background_status(&local_tid, None);
                        }
                    } else if tool_succeeded
                        && let Some(killed_task_id) = extract_killed_background_task_id(
                            merged_update.display_name(),
                            merged_update.args.as_ref(),
                        )
                    {
                        let removed = self
                            .agy_background_trackers
                            .get_mut(&local_tid)
                            .and_then(|tracker| tracker.kill_task(&killed_task_id));
                        if let Some(tracked) = removed {
                            let mut out = tracked.accumulated_output.clone();
                            if !out.is_empty() && !out.ends_with('\n') {
                                out.push('\n');
                            }
                            out.push_str("[已通过 manage_task(kill) 终止后台任务]");
                            self.settle_agy_detached_task_card(
                                &local_tid,
                                &tracked,
                                ToolStatus::Failed,
                                Some(1),
                                out,
                                now,
                            );
                            let _ = self.db.append_journal_event(
                                Some(&local_tid),
                                "agy.background_task.killed",
                                &serde_json::json!({ "task_id": killed_task_id }).to_string(),
                                now,
                            );
                            self.emit_agy_background_status(&local_tid, None);
                        }
                    } else if tool_succeeded
                        && crate::harness::agy_background::is_manage_task_list_empty(
                            merged_update.display_name(),
                            merged_update.args.as_ref(),
                            &output_text,
                        )
                    {
                        let cleared = self
                            .agy_background_trackers
                            .get_mut(&local_tid)
                            .map(AgyBackgroundTracker::clear_all_tasks)
                            .unwrap_or_default();
                        if !cleared.is_empty() {
                            for tracked in cleared {
                                let mut out = tracked.accumulated_output.clone();
                                if !out.is_empty() && !out.ends_with('\n') {
                                    out.push('\n');
                                }
                                out.push_str("[已通过 manage_task(list) 确认无活跃后台任务并自动核销]");
                                self.settle_agy_detached_task_card(
                                    &local_tid,
                                    &tracked,
                                    ToolStatus::Succeeded,
                                    tracked.is_command.then_some(0),
                                    out,
                                    now,
                                );
                                let _ = self.db.append_journal_event(
                                    Some(&local_tid),
                                    "agy.background_task.reconciled_empty_list",
                                    &serde_json::json!({ "task_id": tracked.task_id }).to_string(),
                                    now,
                                );
                            }
                            self.emit_agy_background_status(&local_tid, None);
                        }
                    } else if !tool_failed
                        && let Some(sub) = detect_agy_subagent_spawn(
                            merged_update.display_name(),
                            merged_update.title.as_deref(),
                            merged_update.args.as_ref(),
                            merged_update.raw_output.as_ref(),
                            &output_text,
                        )
                    {
                        let tracked_sub = TrackedSubagent {
                            subagent_id: sub.subagent_id.clone(),
                            tool_item_id: record.id.clone(),
                            description: sub.description.clone(),
                            role: sub.role.clone(),
                            started_at: state.started_at,
                        };
                        if self
                            .agy_background_trackers
                            .entry(local_tid.clone())
                            .or_default()
                            .track_subagent(tracked_sub)
                        {
                            let _ = self.db.append_journal_event(
                                Some(&local_tid),
                                "agy.subagent.tracked",
                                &serde_json::json!({
                                    "subagent_id": sub.subagent_id,
                                    "description": sub.description,
                                    "tool_item_id": record.id,
                                })
                                .to_string(),
                                now,
                            );
                            self.emit_agy_background_status(&local_tid, None);
                        }
                    } else if tool_succeeded
                        && let Some(killed_subs) = extract_killed_subagents(
                            merged_update.display_name(),
                            merged_update.args.as_ref(),
                        )
                    {
                        let removed = self
                            .agy_background_trackers
                            .get_mut(&local_tid)
                            .map(|tracker| tracker.kill_subagents(&killed_subs))
                            .unwrap_or_default();
                        for sub in removed {
                            self.settle_agy_subagent_card(
                                &local_tid,
                                &sub,
                                false,
                                format!("子代理 {} 已通过 manage_subagents 终止", sub.subagent_id),
                                now,
                            );
                        }
                        self.emit_agy_background_status(&local_tid, None);
                    }

                    // A later ACP update may omit the spawn marker. Only the tracker
                    // can settle a card it owns, even after the foreground call completes.
                    if !record.status.is_running()
                        && self.agy_tool_is_tracked(&local_tid, &record.id)
                    {
                        record.status = ToolStatus::Running;
                        record.duration_ms = None;
                        if let ToolPayload::Command { exit_code, .. } = &mut record.payload {
                            *exit_code = None;
                        }
                    }
                    if record.status.is_running() {
                        self.update_agy_running_action_summary(
                            &local_tid,
                            merged_update.running_action_summary(),
                            now,
                        );
                        self.agy_inflight_tools_by_wire_id
                            .entry(local_tid.clone())
                            .or_default()
                            .insert(wire_id, state);
                    } else {
                        if self
                            .agy_inflight_tools_by_wire_id
                            .get(&local_tid)
                            .is_some_and(HashMap::is_empty)
                        {
                            self.agy_inflight_tools_by_wire_id.remove(&local_tid);
                        }
                        // Keep same-turn follow-up output and permission links on the original card.
                        if let Some(turn) = self.active_agy_turns.get_mut(&local_tid) {
                            turn.tools_by_wire_id.insert(wire_id, state);
                        }
                    }
                    self.persist_agy_tool_card(&local_tid, record, now);
                    if !confirmed_changes.is_empty() {
                        let (merged, changed) = if let Some(turn) =
                            self.active_agy_turns.get_mut(&local_tid)
                        {
                            let next = merge_confirmed_diff_files(
                                &turn.confirmed_file_changes,
                                &confirmed_changes,
                            );
                            let diff_changed = turn.confirmed_file_changes != next;
                            turn.confirmed_file_changes = next.clone();
                            (next, diff_changed)
                        } else {
                            let existing = self
                                .db
                                .load_thread_turn_changes(&local_tid)
                                .unwrap_or_default();
                            let next = merge_confirmed_diff_files(&existing, &confirmed_changes);
                            let diff_changed = existing != next;
                            (next, diff_changed)
                        };
                        if changed && !merged.is_empty() {
                            let _ = self.db.update_thread_turn_changes(
                                &local_tid,
                                &merged,
                                Some(true),
                                now,
                            );
                            self.emit(CoreEvent::TurnChangesUpdated {
                                thread_id: local_tid,
                                changes: merged,
                            });
                        }
                    }
                }
                AgySessionUpdate::UsageContext { used, size } => {
                    if self.active_agy_turns.contains_key(&local_tid) {
                        self.record_child_turn_activity(&local_tid);
                    }
                    let (metrics, host_ttft_ms) =
                        if let Some(turn) = self.active_agy_turns.get_mut(&local_tid) {
                            turn.turn_metrics.context_used_tokens = Some(used);
                            if size > 0 {
                                turn.turn_metrics.context_window_tokens = Some(size);
                            }
                            let ttft = turn.first_output_at.map(|t| {
                                t.saturating_duration_since(turn.started_at).as_millis() as u64
                            });
                            (turn.turn_metrics.clone(), ttft)
                        } else {
                            let mut existing = self
                                .db
                                .get_thread_metadata(&local_tid, now)
                                .ok()
                                .flatten()
                                .map(|t| t.turn_metrics)
                                .unwrap_or_else(TurnMetrics::empty);
                            existing.context_used_tokens = Some(used);
                            if size > 0 {
                                existing.context_window_tokens = Some(size);
                            }
                            (existing, None)
                        };
                    let active_model_id = self
                        .db
                        .get_thread_metadata(&local_tid, now)
                        .ok()
                        .flatten()
                        .and_then(|t| t.model_id);
                    let previous_usage = self
                        .db
                        .load_thread_usage_metrics(&local_tid)
                        .ok()
                        .flatten();
                    let obs = AgyTurnObservation {
                        active_model_id,
                        acp_context_used: Some(used),
                        acp_context_window: (size > 0).then_some(size),
                        prompt_usage: None,
                        host_ttft_ms,
                        host_stream_duration_ms: None,
                        turn_duration_ms: None,
                        previous_usage,
                        is_turn_completion: false,
                    };
                    let _ = self.db.update_thread_turn_metrics(&local_tid, &metrics, now);
                    self.emit(CoreEvent::TurnMetricsUpdated {
                        thread_id: local_tid.clone(),
                        turn_metrics: metrics,
                    });
                    self.schedule_agy_usage_collect(&local_tid, obs, now);
                }
                AgySessionUpdate::ConfigUpdate { config_options } => {
                    if !config_options.is_empty() {
                        if let Some(mode_opt) = config_options
                            .iter()
                            .find(|opt| opt.category.as_deref() == Some("mode") || opt.id == "mode")
                            && !mode_opt.current_value.trim().is_empty()
                            && let Some(client) = self.agy_clients.get(&local_tid)
                        {
                            client.set_acp_reported_mode(Some(&mode_opt.current_value));
                        }
                        let avail = self
                            .agy_available_models
                            .get(&local_tid)
                            .cloned()
                            .unwrap_or_default();
                        self.agy_config_options
                            .insert(local_tid.clone(), config_options.clone());
                        let (current_model, current_thinking) =
                            self.emit_agy_catalog(&config_options, &avail, None);
                        self.sync_agy_thread_config_from_options(
                            &local_tid,
                            current_model,
                            current_thinking,
                            now,
                        );
                    }
                }
                AgySessionUpdate::ModeUpdate { current_mode_id } => {
                    let normalized = AgyModeOption::normalize_mode_id(&current_mode_id);
                    if !normalized.is_empty() {
                        if let Some(client) = self.agy_clients.get(&local_tid) {
                            client.set_acp_reported_mode(Some(&normalized));
                        }
                        let active_is_skip = self
                            .agy_current_modes
                            .get(&local_tid)
                            .is_some_and(|m| {
                                AgyModeOption::is_dangerously_skip_permissions_mode_id(m)
                            })
                            || self
                                .db
                                .get_thread_permission_mode(&local_tid)
                                .ok()
                                .flatten()
                                .is_some_and(|m| {
                                    AgyModeOption::is_dangerously_skip_permissions_mode_id(&m)
                                });
                        let launched_with_skip = self
                            .agy_clients
                            .get(&local_tid)
                            .is_some_and(AgyClient::launched_with_skip_permissions);
                        if active_is_skip
                            && launched_with_skip
                            && normalized.eq_ignore_ascii_case(crate::model::AGY_MODE_DEFAULT)
                        {
                            self.agy_current_modes.insert(
                                local_tid,
                                crate::model::AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS.to_string(),
                            );
                            return;
                        }
                        self.agy_current_modes
                            .insert(local_tid.clone(), normalized.clone());
                        let _ = self
                            .db
                            .update_thread_permission_mode(&local_tid, Some(&normalized), now);
                        let _ = self.db.append_journal_event(
                            Some(&local_tid),
                            "agy.mode.updated",
                            &serde_json::json!({ "mode_id": normalized }).to_string(),
                            now,
                        );
                        self.emit(CoreEvent::SessionModeUpdated {
                            thread_id: local_tid,
                            mode_id: normalized,
                        });
                    }
                }
                AgySessionUpdate::SessionInfo { title } => {
                    if let Some(title) = title.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
                        && self
                            .db
                            .update_thread_title(&local_tid, &title, now)
                            .unwrap_or(false)
                    {
                        let _ = self.db.append_journal_event(
                            Some(&local_tid),
                            "agy.session.info",
                            &serde_json::json!({ "title": title }).to_string(),
                            now,
                        );
                        self.emit(CoreEvent::ThreadTitleUpdated {
                            thread_id: local_tid,
                            title,
                        });
                    }
                }
                AgySessionUpdate::Plan { entries } => {
                    if self.is_stale_agy_stream_event(&local_tid) {
                        return;
                    }
                    self.touch_agy_activity(&local_tid);
                    if self.active_agy_turns.contains_key(&local_tid) {
                        self.record_child_turn_activity(&local_tid);
                    }
                    self.emit(CoreEvent::AgyPlanUpdated {
                        thread_id: local_tid,
                        plan: AgyPlanSnapshot { entries },
                    });
                }
                AgySessionUpdate::AvailableCommands { commands } => {
                    if self.is_stale_agy_stream_event(&local_tid) {
                        return;
                    }
                    let normalized = crate::model::normalize_agy_slash_commands(commands);
                    let workspace_id = self
                        .db
                        .get_thread_metadata(&local_tid, now)
                        .ok()
                        .flatten()
                        .map(|t| t.workspace_id)
                        .unwrap_or_default();
                    if !workspace_id.trim().is_empty() {
                        let _ = self
                            .db
                            .save_agy_workspace_commands(&workspace_id, &normalized, now);
                    }
                    self.emit(CoreEvent::AgyCommandsUpdated {
                        workspace_id,
                        thread_id: Some(local_tid),
                        commands: normalized,
                    });
                }
                AgySessionUpdate::Other { .. } => {}
            },
            AgyEvent::PermissionRequested(req) => {
                if self.is_stale_agy_stream_event(&local_tid) {
                    if let Some(client) = self.agy_clients.get(&local_tid) {
                        let _ = client.reply_server_request(
                            &req.request_key,
                            AgyPermissionRequest::cancel_response(),
                        );
                    }
                    return;
                }
                let thread_cwd = self
                    .db
                    .get_thread_working_dir(&local_tid)
                    .ok()
                    .flatten()
                    .or_else(|| {
                        self.db
                            .get_thread_metadata(&local_tid, now)
                            .ok()
                            .flatten()
                            .and_then(|m| self.db.get_project_path(&m.workspace_id).ok().flatten())
                    });
                let blocked_reason = [
                    req.command.as_deref(),
                    req.description.as_deref(),
                    req.tool_title.as_deref(),
                ]
                .into_iter()
                .flatten()
                .find_map(|cmd| {
                    crate::delegation::detect_forbidden_git_worktree_add_command(
                        &self.db,
                        cmd,
                        req.cwd.as_deref(),
                        thread_cwd.as_deref(),
                    )
                });
                if let Some(reason) = blocked_reason {
                    if let Some(client) = self.agy_clients.get(&local_tid) {
                        let reply = req.build_response(&InteractionResolution::Rejected {
                            note: Some(reason.clone()),
                        });
                        let _ = client.reply_server_request(&req.request_key, reply);
                    }
                    let _ = self.db.append_journal_event(
                        Some(&local_tid),
                        "worktree.policy.blocked",
                        &serde_json::json!({
                            "harness": "agy",
                            "tool_name": req.tool_name,
                            "command": req.command,
                            "cwd": req.cwd,
                            "reason": reason,
                        })
                        .to_string(),
                        now,
                    );
                    self.persist_and_emit_notice(
                        &local_tid,
                        "worktree-policy-blocked",
                        reason,
                        now,
                    );
                    return;
                }
                if self.should_auto_answer_agy_permission(&local_tid)
                    && let Some(option_id) = req.select_auto_allow_option_id()
                {
                    let option_id_owned = option_id.to_string();
                    if let Some(client) = self.agy_clients.get(&local_tid) {
                        let _ = client.reply_server_request(
                            &req.request_key,
                            AgyPermissionRequest::selected_response(&option_id_owned),
                        );
                    }
                    self.touch_agy_activity(&local_tid);
                    if self.active_agy_turns.contains_key(&local_tid) {
                        self.record_child_turn_activity(&local_tid);
                    }
                    let _ = self.db.append_journal_event(
                        Some(&local_tid),
                        "agy.permission.auto_approved",
                        &serde_json::json!({
                            "tool_name": req.tool_name,
                            "option_id": option_id_owned,
                            "command": req.command,
                        })
                        .to_string(),
                        now,
                    );
                    return;
                }
                self.flush_agy_thought_block(&local_tid, now);
                self.flush_agy_text_block(&local_tid, now);
                if self.active_agy_turns.contains_key(&local_tid) {
                    self.record_child_turn_activity(&local_tid);
                }
                let related_tool_id = req
                    .tool_call_id
                    .as_deref()
                    .and_then(|wid| self.agy_tool_item_id(&local_tid, wid));
                let interaction_id = self.next_notice_id("agy-ui");
                let (card, pending_ref) =
                    req.to_interaction_card(interaction_id.clone(), related_tool_id);
                let transcript_item =
                    TranscriptItem::interaction(format!("item-{interaction_id}"), card);
                match self.db.record_pending_interaction(
                    &local_tid,
                    &transcript_item,
                    pending_ref,
                    now,
                ) {
                    Ok(Some((updated_thread, seq_item))) => {
                        self.pending_agy_interactions.insert(
                            interaction_id,
                            PendingAgyInteraction {
                                local_thread_id: local_tid,
                                request_key: req.request_key.clone(),
                                kind: PendingAgyInteractionKind::Permission(req),
                            },
                        );
                        self.emit(CoreEvent::InteractionRequested {
                            updated_thread,
                            item: seq_item,
                        });
                    }
                    Ok(None) => {
                        if let Some(client) = self.agy_clients.get(&local_tid) {
                            let _ = client.reply_server_request(
                                &req.request_key,
                                AgyPermissionRequest::cancel_response(),
                            );
                        }
                    }
                    Err(err) => {
                        if let Some(client) = self.agy_clients.get(&local_tid) {
                            let _ = client.reply_server_request(
                                &req.request_key,
                                AgyPermissionRequest::cancel_response(),
                            );
                        }
                        self.emit(CoreEvent::Error {
                            operation: "AgyPermissionRequested".into(),
                            message: err.to_string(),
                        });
                    }
                }
            }
            AgyEvent::ElicitationRequested(req) => {
                if self.is_stale_agy_stream_event(&local_tid) {
                    if let Some(client) = self.agy_clients.get(&local_tid) {
                        let _ = client.reply_server_request(
                            &req.request_key,
                            AgyElicitationRequest::cancel_response(),
                        );
                    }
                    return;
                }
                self.flush_agy_thought_block(&local_tid, now);
                self.flush_agy_text_block(&local_tid, now);
                if self.active_agy_turns.contains_key(&local_tid) {
                    self.record_child_turn_activity(&local_tid);
                }
                let related_tool_id = req
                    .tool_call_id
                    .as_deref()
                    .and_then(|wid| self.agy_tool_item_id(&local_tid, wid));
                let interaction_id = self.next_notice_id("agy-ui");
                let (card, pending_ref) =
                    req.to_interaction_card(interaction_id.clone(), related_tool_id);
                let transcript_item =
                    TranscriptItem::interaction(format!("item-{interaction_id}"), card);
                match self.db.record_pending_interaction(
                    &local_tid,
                    &transcript_item,
                    pending_ref,
                    now,
                ) {
                    Ok(Some((updated_thread, seq_item))) => {
                        self.pending_agy_interactions.insert(
                            interaction_id,
                            PendingAgyInteraction {
                                local_thread_id: local_tid,
                                request_key: req.request_key.clone(),
                                kind: PendingAgyInteractionKind::Elicitation(req),
                            },
                        );
                        self.emit(CoreEvent::InteractionRequested {
                            updated_thread,
                            item: seq_item,
                        });
                    }
                    Ok(None) => {
                        if let Some(client) = self.agy_clients.get(&local_tid) {
                            let _ = client.reply_server_request(
                                &req.request_key,
                                AgyElicitationRequest::cancel_response(),
                            );
                        }
                    }
                    Err(err) => {
                        if let Some(client) = self.agy_clients.get(&local_tid) {
                            let _ = client.reply_server_request(
                                &req.request_key,
                                AgyElicitationRequest::cancel_response(),
                            );
                        }
                        self.emit(CoreEvent::Error {
                            operation: "AgyElicitationRequested".into(),
                            message: err.to_string(),
                        });
                    }
                }
            }
            AgyEvent::ServerRequestRejected { method, reason, .. } => {
                let notice_text =
                    format!("暂未支持的 agy 双向请求 `{method}`（已返回 -32601）：{reason}");
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "agy.server_request.rejected",
                    &serde_json::json!({
                        "method": method,
                        "reason": reason,
                    })
                    .to_string(),
                    now,
                );
                self.persist_and_emit_notice(
                    &local_tid,
                    "agy-srvreq-unsupported",
                    notice_text,
                    now,
                );
            }
            AgyEvent::PromptCompleted {
                request_id,
                stop_reason,
                usage,
                message_id,
                error,
                ..
            } => {
                if let Some(aborted) = self.agy_aborted_prompt_ids.get_mut(&local_tid)
                    && aborted.remove(&request_id)
                {
                    if aborted.is_empty() {
                        self.agy_aborted_prompt_ids.remove(&local_tid);
                    }
                    return;
                }

                if let Some(turn) = self.active_agy_turns.get_mut(&local_tid) {
                    turn.in_flight_prompt_ids.remove(&request_id);
                    if let Some(ref msg_id) = message_id
                        && turn.active_text_message_id.is_none()
                    {
                        turn.active_text_message_id = Some(msg_id.clone());
                    }
                    if let Some(ref u) = usage
                        && turn.turn_metrics.context_used_tokens.is_none()
                        && let Some(tokens) = u.total_tokens.or(u.input_tokens)
                    {
                        turn.turn_metrics.context_used_tokens = Some(tokens);
                    }
                    if !turn.in_flight_prompt_ids.is_empty() {
                        // Even on intermediate steered prompt completions, commit any reported
                        // ACP usage immediately so per-turn fees are never lost (R-007 final).
                        if let Some(ref u) = usage {
                            let active_model_id = turn.executed_model_id.clone().or_else(|| {
                                self.db
                                    .get_thread_metadata(&local_tid, now)
                                    .ok()
                                    .flatten()
                                    .and_then(|t| t.model_id)
                            });
                            let previous_usage = self
                                .db
                                .load_thread_usage_metrics(&local_tid)
                                .ok()
                                .flatten();
                            let committed = apply_agy_acp_turn_completion(
                                previous_usage,
                                active_model_id.as_deref(),
                                turn.turn_metrics.context_used_tokens,
                                turn.turn_metrics.context_window_tokens,
                                Some(u),
                                None,
                                None,
                                None,
                                &self.price_catalog,
                            );
                            if !committed.is_empty() {
                                let gen_entry = self
                                    .agy_usage_generations
                                    .entry(local_tid.clone())
                                    .or_insert(0);
                                *gen_entry = gen_entry.saturating_add(1);
                                let _ = self
                                    .db
                                    .update_thread_usage_metrics(&local_tid, &committed);
                                let usage_permille = committed.context_usage_permille;
                                self.emit(CoreEvent::ThreadUsageUpdated {
                                    thread_id: local_tid.clone(),
                                    usage: committed,
                                });
                                self.on_long_session_usage_updated(&local_tid, usage_permille, now);
                            }
                        }
                        self.record_child_turn_activity(&local_tid);
                        return;
                    }
                }

                self.flush_agy_thought_block(&local_tid, now);
                self.flush_agy_text_block(&local_tid, now);
                let finished_turn = self.active_agy_turns.remove(&local_tid);
                self.clear_child_turn_activity(&local_tid);
                if let (Some(msg_id), Some(item_id)) = (
                    message_id.as_deref(),
                    finished_turn
                        .as_ref()
                        .and_then(|t| t.last_persisted_text_item_id.as_deref()),
                ) {
                    let _ = self.db.set_transcript_item_native_message_id(
                        &local_tid, item_id, msg_id,
                    );
                }
                self.touch_agy_activity(&local_tid);

                let mut metrics = finished_turn
                    .as_ref()
                    .map(|t| t.turn_metrics.clone())
                    .or_else(|| {
                        self.db
                            .get_thread_metadata(&local_tid, now)
                            .ok()
                            .flatten()
                            .map(|t| t.turn_metrics)
                    })
                    .unwrap_or_else(TurnMetrics::empty);
                if let Some(ref turn) = finished_turn {
                    metrics.elapsed_secs = Some(turn.started_at.elapsed().as_secs());
                }

                // Collect & persist complete agy usage, performance, cache, and cost metrics.
                let completed_instant = Instant::now();
                let active_model_id = finished_turn
                    .as_ref()
                    .and_then(|t| t.executed_model_id.clone())
                    .or_else(|| {
                        self.db
                            .get_thread_metadata(&local_tid, now)
                            .ok()
                            .flatten()
                            .and_then(|t| t.model_id)
                    });
                let previous_usage = self
                    .db
                    .load_thread_usage_metrics(&local_tid)
                    .ok()
                    .flatten();
                let (host_ttft_ms, host_stream_duration_ms, turn_duration_ms) =
                    if let Some(ref turn) = finished_turn {
                        let total_ms = completed_instant
                            .saturating_duration_since(turn.started_at)
                            .as_millis() as u64;
                        let ttft = turn.first_output_at.map(|t| {
                            t.saturating_duration_since(turn.started_at).as_millis() as u64
                        });
                        let stream_ms = turn.first_output_at.map(|t| {
                            completed_instant
                                .saturating_duration_since(t)
                                .as_millis() as u64
                        });
                        (ttft, stream_ms, Some(total_ms))
                    } else {
                        (None, None, None)
                    };
                // R-007 final: synchronously commit THIS turn's deterministic ACP tokens, cost
                // (priced under THIS turn's model), TTFT, and duration to SQLite before scheduling
                // background native transcript/DB enrichment, so no completed turn is ever lost or
                // summed across models if superseded by a subsequent SelectThread/UsageContext.
                let committed_usage = apply_agy_acp_turn_completion(
                    previous_usage,
                    active_model_id.as_deref(),
                    metrics.context_used_tokens,
                    metrics.context_window_tokens,
                    usage.as_ref(),
                    host_ttft_ms,
                    host_stream_duration_ms,
                    turn_duration_ms,
                    &self.price_catalog,
                );
                let final_usage_permille = committed_usage.context_usage_permille;
                if !committed_usage.is_empty() {
                    let _ = self
                        .db
                        .update_thread_usage_metrics(&local_tid, &committed_usage);
                    self.emit(CoreEvent::ThreadUsageUpdated {
                        thread_id: local_tid.clone(),
                        usage: committed_usage.clone(),
                    });
                }
                let prompt_was_compact = finished_turn
                    .as_ref()
                    .is_some_and(|t| t.prompt_is_compact);
                let compact_context_tokens = committed_usage
                    .context_used_tokens
                    .or(metrics.context_used_tokens)
                    .filter(|&v| v > 0);
                let obs = AgyTurnObservation {
                    active_model_id,
                    acp_context_used: metrics.context_used_tokens,
                    acp_context_window: metrics.context_window_tokens,
                    prompt_usage: None,
                    host_ttft_ms,
                    host_stream_duration_ms,
                    turn_duration_ms,
                    previous_usage: (!committed_usage.is_empty()).then_some(committed_usage),
                    is_turn_completion: false,
                };
                self.schedule_agy_usage_collect(&local_tid, obs, now);
                self.trigger_agy_quota_refresh(false);

                let is_cancelled = stop_reason == "cancelled";
                let had_error = error.is_some();
                if stop_reason == "end_turn"
                    && !had_error
                    && finished_turn
                        .as_ref()
                        .is_some_and(|t| t.prompt_is_compact && !t.emitted_assistant_text)
                {
                    let notice_text = match compact_context_tokens {
                        Some(tokens) => format!(
                            "上下文压缩已完成（当前上下文约 {}）",
                            crate::model::format_compact_tokens(tokens)
                        ),
                        None => "上下文压缩已完成".to_string(),
                    };
                    self.persist_and_emit_notice(
                        &local_tid,
                        "agy-compact-done",
                        notice_text,
                        now,
                    );
                }
                let native_status = self
                    .agy_session_ids
                    .get(&local_tid)
                    .map(|sid| self.agy_native_reader.read_conversation_status(sid))
                    .unwrap_or(AgyNativeStatus::Unknown);
                let bg_status = self.emit_agy_background_status(&local_tid, Some(native_status));
                let has_active_bg_work = self
                    .agy_background_trackers
                    .get(&local_tid)
                    .is_some_and(AgyBackgroundTracker::has_active_work)
                    || self
                        .agy_wake_observers
                        .get(&local_tid)
                        .is_some_and(AgyWakeObserver::is_observing);

                if is_cancelled || had_error {
                    self.agy_inflight_tools_by_wire_id.remove(&local_tid);
                    self.settle_running_tools_for_thread(&local_tid, now);
                } else if !has_active_bg_work && native_status == AgyNativeStatus::Idle {
                    self.settle_idle_agy_tools(&local_tid, now);
                }

                let has_pending_interactions = self
                    .db
                    .get_thread_metadata(&local_tid, now)
                    .ok()
                    .flatten()
                    .is_some_and(|meta| meta.has_pending_interactions());
                let final_state = if has_pending_interactions {
                    ThreadRunState::NeedsAttention
                } else if is_cancelled || had_error {
                    ThreadRunState::Idle
                } else if has_active_bg_work {
                    ThreadRunState::Running {
                        action_summary: bg_status.summary,
                    }
                } else {
                    ThreadRunState::Completed
                };

                let _ = self.db.update_thread_state_and_metrics(
                    &local_tid,
                    &final_state,
                    &metrics,
                    now,
                );
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "agy.turn.completed",
                    &serde_json::json!({
                        "request_id": request_id,
                        "stop_reason": stop_reason,
                        "had_error": had_error,
                        "background_listening": has_active_bg_work,
                    })
                    .to_string(),
                    now,
                );
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: local_tid.clone(),
                    state: final_state,
                    turn_metrics: metrics,
                });

                if let Some(err) = error {
                    self.record_delegation_terminal_for_child(
                        &local_tid,
                        DelegationPhase::Failed,
                        Some(&err.message),
                        now,
                    );
                    self.on_target_thread_terminal(
                        &local_tid,
                        WatchTerminalOutcome::Failed,
                        Some(&err.message),
                        now,
                    );
                    self.persist_and_emit_notice(
                        &local_tid,
                        "agy-turn-failed",
                        format!("agy 回合失败：{}", err.message),
                        now,
                    );
                    self.emit(CoreEvent::Error {
                        operation: "AgyTurn".into(),
                        message: err.message,
                    });
                } else if is_cancelled {
                    self.record_delegation_terminal_for_child(
                        &local_tid,
                        DelegationPhase::Cancelled,
                        Some("agy 回合已取消"),
                        now,
                    );
                    self.on_target_thread_terminal(
                        &local_tid,
                        WatchTerminalOutcome::Cancelled,
                        Some("agy 回合已取消"),
                        now,
                    );
                } else if !has_active_bg_work && !has_pending_interactions {
                    let has_armed_watch = has_armed_watch_for_target(&self.db, &local_tid);
                    let gate_ready = !has_armed_watch || native_status == AgyNativeStatus::Idle;
                    if gate_ready {
                        self.record_delegation_terminal_for_child(
                            &local_tid,
                            DelegationPhase::Succeeded,
                            None,
                            now,
                        );
                    }
                    // `on_target_thread_terminal` strictly checks agy Gate-4 (including `Idle`).
                    self.on_target_thread_terminal(
                        &local_tid,
                        WatchTerminalOutcome::Succeeded,
                        None,
                        now,
                    );
                }
                if prompt_was_compact || self.is_long_session_auto_compacting(&local_tid) {
                    let compact_ok = stop_reason == "end_turn" && !had_error && !is_cancelled;
                    self.on_long_session_compaction_finished(&local_tid, compact_ok, now);
                }
                if !has_pending_interactions {
                    if !has_active_bg_work {
                        self.on_long_session_usage_updated(&local_tid, final_usage_permille, now);
                    }
                    self.drain_pending_watches_for_parent(&local_tid, now);
                    self.drain_thread_mailbox_on_idle(&local_tid, now);
                }
                self.sample_and_emit_memory();
            }
            AgyEvent::TransportClosed {
                reason,
                recent_stderr,
            } => {
                self.handle_agy_disconnect(local_tid, reason, recent_stderr, now);
            }
        }
    }

    pub(super) fn tick_agy_background_and_wake_observers(&mut self, now: i64) {
        if self.agy_clients.is_empty() {
            return;
        }
        let poll_now = Instant::now();
        let mut active_tids: Vec<String> = self.agy_clients.keys().cloned().collect();
        active_tids.sort();

        for local_tid in active_tids {
            let Some(native_sid) = self.agy_session_ids.get(&local_tid).cloned() else {
                continue;
            };
            let has_local_bg = self
                .agy_background_trackers
                .get(&local_tid)
                .is_some_and(AgyBackgroundTracker::has_active_work);
            let is_observing = self
                .agy_wake_observers
                .get(&local_tid)
                .is_some_and(AgyWakeObserver::is_observing);
            let last_native_running = self
                .agy_wake_observers
                .get(&local_tid)
                .is_some_and(|obs| obs.last_native_status() == AgyNativeStatus::Running);
            let has_armed_watch = has_armed_watch_for_target(&self.db, &local_tid);
            if !has_local_bg && !is_observing && !last_native_running && !has_armed_watch {
                continue;
            }
            let due = self
                .agy_wake_observers
                .get(&local_tid)
                .is_none_or(|obs| obs.should_poll(self.agy_wake_poll_interval, poll_now));
            if !due {
                continue;
            }

            let has_active_fg = self.active_agy_turns.contains_key(&local_tid);
            let reader = Arc::clone(&self.agy_native_reader);
            let wake_window = self.agy_wake_expect_timeout;

            let mut tracker = self
                .agy_background_trackers
                .remove(&local_tid)
                .unwrap_or_default();
            let mut observer = self
                .agy_wake_observers
                .remove(&local_tid)
                .unwrap_or_default();
            let outcome = observer.poll(
                &native_sid,
                reader.as_ref(),
                &mut tracker,
                has_active_fg,
                wake_window,
                poll_now,
            );
            let remaining_bg_work = tracker.has_active_work() || observer.is_observing();
            self.agy_background_trackers
                .insert(local_tid.clone(), tracker);
            self.agy_wake_observers.insert(local_tid.clone(), observer);

            let mut had_meaningful_activity = false;

            // 1. Stream incremental task log deltas to UI.
            for log_delta in outcome.task_log_deltas {
                had_meaningful_activity = true;
                self.emit(CoreEvent::ToolOutputDelta {
                    thread_id: local_tid.clone(),
                    item_id: log_delta.tool_item_id,
                    delta: log_delta.delta,
                });
            }

            // 2. Persist & emit settled subagents.
            for settled_sub in outcome.settled_subagents {
                had_meaningful_activity = true;
                let detail = if settled_sub.succeeded {
                    format!("子代理 {} 已执行完成（CASCADE_RUN_STATUS_IDLE）", settled_sub.subagent.subagent_id)
                } else {
                    format!("子代理 {} 已终止或归属核验异常已结清", settled_sub.subagent.subagent_id)
                };
                self.settle_agy_subagent_card(
                    &local_tid,
                    &settled_sub.subagent,
                    settled_sub.succeeded,
                    detail,
                    now,
                );
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "agy.subagent.settled",
                    &serde_json::json!({
                        "subagent_id": settled_sub.subagent.subagent_id,
                        "succeeded": settled_sub.succeeded,
                    })
                    .to_string(),
                    now,
                );
            }

            // 3. Persist & emit settled detached background tasks (tool card + idempotent notice).
            for settled_task in outcome.settled_tasks {
                had_meaningful_activity = true;
                let settlement = settled_task.settlement;
                let tool_status = match settlement.kind {
                    BackgroundTaskSettlementKind::Cancelled => ToolStatus::Failed,
                    BackgroundTaskSettlementKind::Finished => {
                        if settlement.exit_code.is_some_and(|code| code != 0) {
                            ToolStatus::Failed
                        } else {
                            ToolStatus::Succeeded
                        }
                    }
                };
                if let Some(tracked) = settled_task.tracked {
                    let final_output = if tracked.accumulated_output.trim().is_empty() {
                        settlement.result_text.clone()
                    } else if !settlement.result_text.trim().is_empty()
                        && !tracked.accumulated_output.contains(settlement.result_text.trim())
                    {
                        format!("{}\n{}", tracked.accumulated_output, settlement.result_text)
                    } else {
                        tracked.accumulated_output.clone()
                    };
                    self.settle_agy_detached_task_card(
                        &local_tid,
                        &tracked,
                        tool_status,
                        settlement.exit_code.or(Some(if tool_status.is_succeeded() { 0 } else { 1 })),
                        final_output,
                        now,
                    );
                }

                let notice_id = background_settlement_item_id(
                    &native_sid,
                    &settlement.task_number,
                    settlement.step_index,
                );
                let summary_text = match settlement.kind {
                    BackgroundTaskSettlementKind::Finished => {
                        if let Some(code) = settlement.exit_code {
                            format!(
                                "后台任务 {} 已结清（finished，exit_code={}）",
                                settlement.task_id, code
                            )
                        } else {
                            format!("后台任务 {} 已结清（finished）", settlement.task_id)
                        }
                    }
                    BackgroundTaskSettlementKind::Cancelled => {
                        format!("后台任务 {} 已取消（cancelled）", settlement.task_id)
                    }
                };
                let ts = crate::store::format_transcript_timestamp_label(now, now);
                let notice = TranscriptItem::system_notice(notice_id, summary_text, ts);
                if let Ok((seq_item, _)) = self.db.upsert_transcript_item(&local_tid, &notice, now)
                {
                    self.emit(CoreEvent::TranscriptItemUpserted {
                        thread_id: local_tid.clone(),
                        item: seq_item,
                    });
                }
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "agy.background_task.settled",
                    &serde_json::json!({
                        "task_id": settlement.task_id,
                        "step_index": settlement.step_index,
                        "kind": settlement.kind.as_str(),
                        "exit_code": settlement.exit_code,
                    })
                    .to_string(),
                    now,
                );
            }

            // 4. Persist & emit autonomous wake replies idempotently via deterministic item IDs.
            for reply in outcome.wake_replies {
                had_meaningful_activity = true;
                if let Some(ref thought) = reply.thinking {
                    let thought_id = wake_thought_item_id(&native_sid, reply.step_index);
                    let rec = ToolCallRecord {
                        id: thought_id,
                        category: ToolCategory::Agent,
                        tool_name: "reasoning".to_string(),
                        summary: "agy 自主唤醒思考".to_string(),
                        status: ToolStatus::Succeeded,
                        line_count: Some(thought.lines().count()),
                        duration_ms: None,
                        payload: ToolPayload::Text {
                            detail: thought.clone(),
                        },
                        expanded: false,
                    };
                    let item = TranscriptItem::tool_call(rec);
                    if let Ok((seq_item, blob_meta)) =
                        self.db.upsert_transcript_item(&local_tid, &item, now)
                    {
                        if let Some(meta) = blob_meta {
                            self.emit(CoreEvent::PayloadBlobStored { meta });
                        }
                        self.emit(CoreEvent::TranscriptItemUpserted {
                            thread_id: local_tid.clone(),
                            item: seq_item,
                        });
                    }
                }
                let reply_id = wake_reply_item_id(&native_sid, reply.step_index);
                let ts = crate::store::format_transcript_timestamp_label(now, now);
                let msg = TranscriptItem::assistant(reply_id, reply.content.clone(), ts, false);
                if let Ok((seq_item, _)) = self.db.upsert_transcript_item(&local_tid, &msg, now) {
                    self.emit(CoreEvent::TranscriptItemUpserted {
                        thread_id: local_tid.clone(),
                        item: seq_item,
                    });
                }
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "agy.wake.reply_synced",
                    &serde_json::json!({
                        "step_index": reply.step_index,
                        "native_session_id": native_sid,
                    })
                    .to_string(),
                    now,
                );
            }

            if had_meaningful_activity {
                self.touch_agy_activity(&local_tid);
            }

            let bg_status = self.emit_agy_background_status(&local_tid, Some(outcome.native_status));

            // 5. Reconcile thread run state between "后台监听中" and Completed once settled.
            if !has_active_fg
                && let Ok(Some(meta)) = self.db.get_thread_metadata(&local_tid, now)
                && !meta.has_pending_interactions()
            {
                if remaining_bg_work {
                    let listening_state = ThreadRunState::Running {
                        action_summary: bg_status.summary,
                    };
                    if meta.state != listening_state {
                        let _ = self.db.update_thread_state_and_metrics(
                            &local_tid,
                            &listening_state,
                            &meta.turn_metrics,
                            now,
                        );
                        self.emit(CoreEvent::ThreadStateUpdated {
                            thread_id: local_tid.clone(),
                            state: listening_state,
                            turn_metrics: meta.turn_metrics,
                        });
                    }
                } else if meta
                    .state
                    .running_summary()
                    .is_some_and(|s| s.starts_with("后台监听中"))
                {
                    let completed = ThreadRunState::Completed;
                    let _ = self.db.update_thread_state_and_metrics(
                        &local_tid,
                        &completed,
                        &meta.turn_metrics,
                        now,
                    );
                    self.record_delegation_terminal_for_child(
                        &local_tid,
                        DelegationPhase::Succeeded,
                        None,
                        now,
                    );
                    self.emit(CoreEvent::ThreadStateUpdated {
                        thread_id: local_tid.clone(),
                        state: completed,
                        turn_metrics: meta.turn_metrics,
                    });
                    self.touch_agy_activity(&local_tid);
                }
                if !remaining_bg_work && outcome.native_status == AgyNativeStatus::Idle {
                    if has_armed_watch {
                        self.record_delegation_terminal_for_child(
                            &local_tid,
                            DelegationPhase::Succeeded,
                            None,
                            now,
                        );
                        self.on_target_thread_terminal(
                            &local_tid,
                            WatchTerminalOutcome::Succeeded,
                            None,
                            now,
                        );
                    }
                    self.drain_pending_watches_for_parent(&local_tid, now);
                    self.drain_thread_mailbox_on_idle(&local_tid, now);
                }
            }
        }
    }

    /// Best-effort cancels in-flight agy turns, sends ACP `session/close` when supported,
    /// and tears down the per-session `AgyClient` process tree upon archive (`WO-007`).
    pub(super) fn best_effort_agy_archive_thread(&mut self, local_tid: &str, now: i64) -> bool {
        self.flush_agy_thought_block(local_tid, now);
        self.flush_agy_text_block(local_tid, now);
        let active_turn = self.active_agy_turns.remove(local_tid);
        self.clear_child_turn_activity(local_tid);
        if let Some(ref stopped) = active_turn {
            let aborted = self
                .agy_aborted_prompt_ids
                .entry(local_tid.to_string())
                .or_default();
            aborted.extend(stopped.in_flight_prompt_ids.iter().copied());
        }
        if let Some(q) = self.agy_lifecycles.get_mut(local_tid) {
            let _ = q.remove_queued_prompts(|p| p.thread.id == local_tid);
        }
        let pending_ids: Vec<String> = self
            .pending_agy_interactions
            .iter()
            .filter(|(_, p)| p.local_thread_id == local_tid)
            .map(|(iid, _)| iid.clone())
            .collect();
        for iid in pending_ids {
            if let Some(pending) = self.pending_agy_interactions.remove(&iid)
                && let Some(client) = self.agy_clients.get(local_tid)
            {
                let cancel = match &pending.kind {
                    PendingAgyInteractionKind::Permission(_) => {
                        AgyPermissionRequest::cancel_response()
                    }
                    PendingAgyInteractionKind::Elicitation(_) => {
                        AgyElicitationRequest::cancel_response()
                    }
                };
                let _ = client.reply_server_request(&pending.request_key, cancel);
            }
        }
        if active_turn.is_some() {
            self.settle_running_tools_for_thread(local_tid, now);
        }

        let native_sid = self.agy_session_ids.remove(local_tid);
        self.agy_background_trackers.remove(local_tid);
        self.agy_inflight_tools_by_wire_id.remove(local_tid);
        self.agy_wake_observers.remove(local_tid);
        self.agy_last_emitted_bg_status.remove(local_tid);
        self.agy_last_activity_at.remove(local_tid);
        self.agy_auto_reclaim_blocked_kinds.remove(local_tid);
        self.agy_config_options.remove(local_tid);
        self.agy_available_models.remove(local_tid);
        self.agy_prompt_image_support.remove(local_tid);
        self.agy_current_modes.remove(local_tid);
        self.agy_pending_mode_restore.remove(local_tid);
        self.agy_lifecycles.remove(local_tid);

        let mut synced_native = false;
        if let Some(mut client) = self.agy_clients.remove(local_tid) {
            let _ = client.cancel_all_pending_server_requests();
            if let Some(ref sid) = native_sid {
                if active_turn.is_some() {
                    let _ = client.session_cancel(sid);
                }
                if client.session_close(sid).is_ok() {
                    synced_native = true;
                }
            }
            let _ = client.shutdown(Duration::from_secs(2));
            let _ = self.db.append_journal_event(
                Some(local_tid),
                "agy.thread.archived",
                &serde_json::json!({
                    "native_session_id": native_sid,
                    "session_close_synced": synced_native,
                    "process_torn_down": true,
                })
                .to_string(),
                now,
            );
            return true;
        }
        synced_native
    }

    /// Gracefully closes a single idle `agy` thread's subprocess and clears all in-memory
    /// per-thread `agy` runtime caches without altering SQLite persistence (`WO-029`).
    pub(super) fn shutdown_agy_session_for_thread(&mut self, local_tid: &str) {
        self.session_credentials
            .revoke_for_thread(local_tid, Some(HarnessKind::Agy));
        if let Some(rx) = self.agy_reclaim_done_rxs.remove(local_tid) {
            let _ = rx.recv_timeout(Duration::from_secs(4));
        }
        if let Some(handle) = self.agy_reclaim_workers.remove(local_tid) {
            let _ = handle.join();
        }
        let native_sid = self.agy_session_ids.remove(local_tid);
        self.active_agy_turns.remove(local_tid);
        self.agy_aborted_prompt_ids.remove(local_tid);
        self.pending_agy_interactions
            .retain(|_, p| p.local_thread_id != local_tid);
        self.agy_background_trackers.remove(local_tid);
        self.agy_inflight_tools_by_wire_id.remove(local_tid);
        self.agy_wake_observers.remove(local_tid);
        self.agy_last_emitted_bg_status.remove(local_tid);
        self.agy_last_activity_at.remove(local_tid);
        self.agy_auto_reclaim_blocked_kinds.remove(local_tid);
        self.agy_config_options.remove(local_tid);
        self.agy_available_models.remove(local_tid);
        self.agy_prompt_image_support.remove(local_tid);
        self.agy_current_modes.remove(local_tid);
        self.agy_lifecycles.remove(local_tid);

        if let Some(mut client) = self.agy_clients.remove(local_tid) {
            let _ = client.cancel_all_pending_server_requests();
            if let Some(ref sid) = native_sid {
                let _ = client.session_close(sid);
            }
            let _ = client.shutdown(Duration::from_secs(2));
        }
    }

    /// Gracefully closes a single `agy` thread's subprocess and invalidates in-flight native
    /// usage collection for seamless native session relay (`WO-126`) without affecting other
    /// `agy` threads.
    pub(super) fn shutdown_agy_session_for_relay(&mut self, local_tid: &str, now: i64) {
        let had_client = self.agy_clients.contains_key(local_tid);
        self.agy_pending_mode_restore.remove(local_tid);
        self.agy_usage_queued.remove(local_tid);
        let gen_entry = self
            .agy_usage_generations
            .entry(local_tid.to_string())
            .or_insert(0);
        *gen_entry = gen_entry.saturating_add(1);
        self.shutdown_agy_session_for_thread(local_tid);
        if had_client {
            let _ = self.db.append_journal_event(
                Some(local_tid),
                "agy.thread.seamless_relay_detached",
                &serde_json::json!({ "process_torn_down": true }).to_string(),
                now,
            );
        }
    }

    /// Handles [`UiCommand::EditAndRerunAgyMessage`] (`WO-029`):
    /// validates local idle `agy` state, clones & truncates the native `agy` SQLite DB
    /// (or resets to a fresh session when editing Turn 1), tears down the old `agy` process,
    /// truncates Workbench SQLite from `item_id` onwards, emits [`CoreEvent::ThreadTailPageLoaded`],
    /// and immediately submits `new_content` for rerun.
    pub(super) fn handle_edit_and_rerun_agy_message(
        &mut self,
        thread_id: String,
        item_id: String,
        new_content: String,
        now: i64,
    ) {
        const OP: &str = "EditAndRerunAgyMessage";
        let emit_err = |worker: &Self, message: String| {
            worker.emit(CoreEvent::Error {
                operation: OP.to_string(),
                message,
            });
        };

        let tid = thread_id.trim();
        let mid = item_id.trim();
        let trimmed_content = new_content.trim();
        if tid.is_empty() || mid.is_empty() {
            emit_err(self, "编辑重跑失败：缺少目标会话或消息 ID".to_string());
            return;
        }
        if trimmed_content.is_empty() {
            emit_err(self, "编辑后的消息内容不能为空".to_string());
            return;
        }

        let thread = match self.db.get_thread_metadata(tid, now) {
            Ok(Some(meta)) => meta,
            Ok(None) => {
                emit_err(self, format!("未找到会话：{tid}"));
                return;
            }
            Err(err) => {
                emit_err(self, format!("读取会话元数据失败：{err}"));
                return;
            }
        };

        if self
            .db
            .get_thread_archived_at_ms(tid)
            .ok()
            .flatten()
            .is_some()
        {
            emit_err(
                self,
                "已归档会话仅支持查看，请先取消归档再编辑重跑".to_string(),
            );
            return;
        }

        if thread.harness != HarnessKind::Agy {
            emit_err(
                self,
                format!(
                    "当前会话 Harness 为 {}，仅本地 agy 会话支持编辑回退并重跑",
                    thread.harness.label()
                ),
            );
            return;
        }

        let is_busy = matches!(
            thread.state,
            ThreadRunState::Running { .. } | ThreadRunState::NeedsAttention
        ) || thread.has_pending_interactions()
            || self.active_agy_turns.contains_key(tid)
            || self
                .pending_agy_interactions
                .values()
                .any(|p| p.local_thread_id == tid)
            || self
                .agy_lifecycles
                .get(tid)
                .is_some_and(|q| q.is_reclaiming() || q.queued_prompt_count() > 0)
            || self
                .agy_background_trackers
                .get(tid)
                .is_some_and(|t| t.active_task_count() > 0 || t.running_subagent_count() > 0);
        if is_busy {
            emit_err(
                self,
                "会话正在运行中，请先停止当前回合再编辑重跑".to_string(),
            );
            return;
        }

        let target = match self.db.resolve_agy_rollback_target(tid, mid) {
            Ok(Some(info)) => info,
            Ok(None) => {
                emit_err(
                    self,
                    "未在当前会话中找到可编辑的目标用户消息，未修改历史记录".to_string(),
                );
                return;
            }
            Err(err) => {
                emit_err(self, format!("解析目标用户消息失败：{err}"));
                return;
            }
        };

        if target.target_is_watch_wake {
            emit_err(self, "系统监听唤醒消息不支持编辑回退".to_string());
            return;
        }

        // Fail-closed native DB clone & truncation BEFORE tearing down the process or mutating SQLite.
        let conversations_dir = agy_conversations_dir(self.agy_native_home.as_deref());
        let old_native_sid = thread
            .native_session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let next_native_sid: Option<String> = if target.keep_user_turns_before == 0 {
            None
        } else {
            let Some(ref source_sid) = old_native_sid else {
                emit_err(
                    self,
                    "当前 agy 会话缺少原生会话 ID，无法安全回退历史（未修改当前记录）"
                        .to_string(),
                );
                return;
            };
            match clone_and_truncate_agy_native_db(
                &conversations_dir,
                source_sid,
                target.keep_user_turns_before,
            ) {
                Ok(new_sid) => Some(new_sid),
                Err(err) => {
                    emit_err(
                        self,
                        format!("克隆并裁剪 agy 原生会话库失败（未修改当前记录）：{}", err.message),
                    );
                    return;
                }
            }
        };

        // Preserve thread's confirmed agy execution mode before tearing down the old process.
        // WO-026 DB-persisted `permission_mode` takes strict priority on reload; only stash
        // in-memory mode as a fallback when no persisted mode exists yet.
        let preserved_mode = if thread.permission_mode.is_none() {
            self.agy_current_modes.get(tid).cloned()
        } else {
            None
        };

        // Tear down old agy process and runtime maps so the rerun boots cleanly on the new session.
        self.shutdown_agy_session_for_thread(tid);

        if let Err(err) = self
            .db
            .truncate_thread_transcript_from_seq(tid, target.target_item_seq, now)
        {
            if let Some(ref derived_sid) = next_native_sid {
                remove_derived_agy_db(&conversations_dir, derived_sid);
            }
            emit_err(self, format!("截断本地会话记录失败：{err}"));
            return;
        }

        if let Err(err) = self
            .db
            .update_thread_native_session(tid, next_native_sid.as_deref(), now)
        {
            emit_err(self, format!("更新 agy 原生会话 ID 失败：{err}"));
            return;
        }
        self.emit(CoreEvent::NativeSessionUpdated {
            thread_id: tid.to_string(),
            native_session_id: next_native_sid.clone(),
        });

        let _ = self.db.append_journal_event(
            Some(tid),
            "agy.thread.rolled_back",
            &serde_json::json!({
                "target_item_id": mid,
                "target_item_seq": target.target_item_seq,
                "keep_user_turns_before": target.keep_user_turns_before,
                "old_native_session_id": old_native_sid,
                "new_native_session_id": next_native_sid,
            })
            .to_string(),
            now,
        );

        // Reload tail page and push to UI so truncated suffix disappears immediately.
        if let (Ok(Some(mut refreshed_thread)), Ok(tail_page)) = (
            self.db.get_thread_metadata(tid, now),
            self.db.load_transcript_tail_to_latest_user(
                tid,
                DEFAULT_TRANSCRIPT_PAGE_SIZE,
                MAX_INITIAL_USER_BACKFILL_ITEMS,
            ),
        ) {
            if let Ok(changes) = self.db.load_thread_turn_changes(tid) {
                refreshed_thread.turn_changes = changes;
            }
            self.emit(CoreEvent::ThreadTailPageLoaded {
                thread: refreshed_thread,
                tail_page,
            });
        }

        if let Some(mode_id) = preserved_mode {
            self.agy_pending_mode_restore
                .insert(tid.to_string(), mode_id);
        }

        // Immediately submit the edited prompt on the same thread, preserving model/thinking/mode.
        let origin = SubmitOrigin::User {
            draft_key: "__edit_rerun__".to_string(),
            draft_version: 0,
        };
        match self.db.submit_prompt_with_attachments(
            &thread.workspace_id,
            Some(tid),
            trimmed_content,
            HarnessKind::Agy,
            thread.model_id.as_deref(),
            thread.thinking_level,
            &origin,
            &[],
            &[],
            &[],
            now,
        ) {
            Ok((submitted_thread, user_item, created_new_thread)) => {
                let model_id = thread.model_id.clone();
                let thinking_level = thread.thinking_level;
                self.emit(CoreEvent::PromptSubmitted {
                    thread: submitted_thread.clone(),
                    user_item,
                    created_new_thread,
                    origin,
                });
                self.enqueue_and_dispatch_prompt(
                    submitted_thread,
                    trimmed_content.to_string(),
                    model_id,
                    thinking_level,
                    now,
                );
            }
            Err(err) => {
                emit_err(self, format!("重新提交编辑后的提示词失败：{err}"));
            }
        }
    }
}
