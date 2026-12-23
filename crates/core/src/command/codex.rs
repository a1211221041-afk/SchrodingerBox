//! Codex client lifecycle, prompt dispatch, disconnect reconciliation, and recovery actions.

use super::*;

impl CoreWorker {
    pub(super) fn update_running_action_summary(&mut self, local_tid: &str, summary: String, now: i64) {
        let trimmed = summary.trim();
        if trimmed.is_empty() {
            return;
        }
        // Never overwrite NeedsAttention while pending interactive approvals/questions remain.
        if self
            .pending_server_requests
            .values()
            .any(|p| p.local_thread_id == local_tid)
        {
            return;
        }
        let metrics = if let Some(turn) = self.active_turns.get_mut(local_tid) {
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

    pub(super) fn ensure_codex_client(&mut self) -> Result<&CodexClient, HarnessError> {
        if self.codex_lifecycle.is_reclaiming() {
            return Err(HarnessError::new(
                "Codex 空闲回收正在进行中，等待旧进程完全退出后再操作",
            ));
        }
        if self.codex_client.is_none() {
            let Some(ref factory) = self.codex_factory else {
                return Err(HarnessError::new("Codex 适配器未启用"));
            };
            let client = factory()?;
            client.initialize()?;
            self.codex_client = Some(client);
            self.codex_lifecycle.mark_active();
            self.attached_native_threads.clear();
            self.sample_and_emit_memory();
        }
        Ok(self.codex_client.as_ref().expect("codex client present"))
    }

    pub(super) fn shutdown_codex(&mut self) {
        if let Some(rx) = self.reclaim_done_rx.take() {
            let _ = rx.recv_timeout(Duration::from_secs(4));
        }
        if let Some(handle) = self.reclaim_worker.take() {
            let _ = handle.join();
        }
        if let Some(mut client) = self.codex_client.take() {
            let generation = client.connection_generation();
            self.pending_turn_launches.cancel_generation(generation);
            client.clear_pending_server_requests();
            let _ = client.shutdown(Duration::from_secs(3));
        }
        self.pending_turn_launches.clear();
        for handle in std::mem::take(&mut self.codex_dispatch_workers) {
            let _ = handle.join();
        }
        self.codex_lifecycle.finish_reclaim();
        self.codex_lifecycle.mark_stopped();
        let active_codex_tids: Vec<String> = self.active_turns.keys().cloned().collect();
        self.codex_hosted_threads.clear();
        self.compacting_threads.clear();
        self.interrupting_turns.clear();
        self.active_background_tasks.clear();
        self.attached_native_threads.clear();
        self.active_turns.clear();
        for tid in active_codex_tids {
            self.clear_child_turn_activity(&tid);
        }
        self.cancelled_codex_turns.clear();
        self.codex_cancelled_unconfirmed_launches.clear();
        self.pending_server_requests.clear();
        self.shared.clear_deferred_codex_prompts();
    }

    pub(super) fn resolve_codex_permission_policy(
        &self,
        thread: &ThreadSummary,
    ) -> crate::model::CodexPermissionPolicy {
        let mode = self
            .db
            .get_thread_permission_mode(&thread.id)
            .ok()
            .flatten()
            .or_else(|| thread.permission_mode.clone());
        crate::model::codex_permission_policy(mode.as_deref())
    }

    pub(super) fn dispatch_codex_prompt(
        &mut self,
        thread: &ThreadSummary,
        content: &str,
        images: Vec<ImageAttachment>,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        submitted_at: Instant,
    ) {
        if self.codex_factory.is_none() {
            return;
        }
        self.prune_finished_dispatch_workers();
        let now = unix_epoch_ms();
        let has_active_turn = self.active_turns.contains_key(&thread.id);
        if content.trim().is_empty() && images.is_empty() {
            let err = HarnessError::new("Codex prompt 不能为空（既无正文也无图片附件）");
            if has_active_turn {
                self.handle_codex_steer_error(thread, err, now);
            } else {
                self.handle_codex_dispatch_error(
                    thread,
                    content,
                    &images,
                    model_id.or_else(|| thread.model_id.clone()),
                    thinking_level.or(thread.thinking_level),
                    thread.native_session_id.clone(),
                    false,
                    err,
                    now,
                );
            }
            return;
        }
        let cwd = self
            .db
            .get_thread_working_dir(&thread.id)
            .ok()
            .flatten()
            .or_else(|| self.db.get_project_path(&thread.workspace_id).ok().flatten());
        let requested_model = model_id.or_else(|| thread.model_id.clone());
        let effective_thinking = thinking_level.or(thread.thinking_level);
        let (effective_model, effort) = match validate_codex_model_and_effort(
            &self.codex_catalog,
            requested_model.as_deref(),
            effective_thinking,
        ) {
            Ok(pair) => pair,
            Err(err) => {
                if has_active_turn {
                    self.handle_codex_steer_error(thread, err, now);
                } else {
                    self.handle_codex_dispatch_error(
                        thread,
                        content,
                        &images,
                        requested_model,
                        effective_thinking,
                        thread.native_session_id.clone(),
                        false,
                        err,
                        now,
                    );
                }
                return;
            }
        };
        if !images.is_empty() {
            if let Err(err) = validate_codex_model_supports_images(
                &self.codex_catalog,
                effective_model.as_deref(),
            ) {
                if has_active_turn {
                    self.handle_codex_steer_error(thread, err, now);
                } else {
                    self.handle_codex_dispatch_error(
                        thread,
                        content,
                        &images,
                        effective_model,
                        effective_thinking,
                        thread.native_session_id.clone(),
                        false,
                        err,
                        now,
                    );
                }
                return;
            }
            if let Err(err) = resolve_validated_local_image_paths(self.db.attachments_dir(), &images)
            {
                if has_active_turn {
                    self.handle_codex_steer_error(thread, err, now);
                } else {
                    self.handle_codex_dispatch_error(
                        thread,
                        content,
                        &images,
                        effective_model,
                        effective_thinking,
                        thread.native_session_id.clone(),
                        false,
                        err,
                        now,
                    );
                }
                return;
            }
        }

        // M4-01 guard: enforce at most 1 pending turn launch per local thread before the active
        // turn's `turn_id` is confirmed, preventing cross-turn interleaving under concurrent
        // dispatch or rapid retries (must run before the pre-turn-id steer fallback).
        let has_confirmed_active_turn = self
            .active_turns
            .get(&thread.id)
            .is_some_and(|active| !active.turn_id.trim().is_empty());
        if !has_confirmed_active_turn && self.pending_turn_launches.has_pending(&thread.id) {
            let watch_failure_action = self.revert_in_flight_watch_wake_to_pending(
                &thread.id,
                "父会话已有正在启动的 Codex 回合",
                now,
            );
            if watch_failure_action == WatchWakeFailureAction::NotAWatchWake {
                self.persist_and_emit_notice(
                    &thread.id,
                    "codex-launch-guard",
                    "当前会话已有正在启动的 Codex 回合，已拒绝并发重复启动以防串轮。".to_string(),
                    now,
                );
            }
            return;
        }

        // P1-1 (`C-02`): if this Codex thread already has an active, non-interrupting turn,
        // steer it in place via `turn/steer` (or queue cleanly while compacting / pre-turn-id).
        if let Some((native_tid, expected_turn_id)) = self
            .active_turns
            .get(&thread.id)
            .map(|active| (active.native_thread_id.clone(), active.turn_id.clone()))
            && !self.interrupting_turns.contains_key(&thread.id)
        {
            if self.compacting_threads.contains(&thread.id) || expected_turn_id.trim().is_empty() {
                self.shared.enqueue_deferred_codex_prompt(
                    thread.id.clone(),
                    QueuedCodexPrompt {
                        thread: thread.clone(),
                        content: content.to_string(),
                        images,
                        model_id: effective_model,
                        thinking_level: effective_thinking,
                        submitted_at,
                    },
                );
                return;
            }
            let effective_content =
                self.apply_worktree_forbid_prompt_prefix(&thread.id, &thread.workspace_id, content);
            let local_images =
                match resolve_validated_local_image_paths(self.db.attachments_dir(), &images) {
                    Ok(paths) => paths,
                    Err(err) => {
                        self.handle_codex_steer_error(thread, err, now);
                        return;
                    }
                };
            let input_items = match build_codex_turn_input_items(&effective_content, &local_images) {
                Ok(items) => items,
                Err(err) => {
                    self.handle_codex_steer_error(thread, err, now);
                    return;
                }
            };
            let rpc = match self.ensure_codex_client().and_then(CodexClient::rpc_handle) {
                Ok(rpc) => rpc,
                Err(err) => {
                    if is_transport_disconnect_error(&err) {
                        self.handle_codex_dispatch_error(
                            thread,
                            content,
                            &images,
                            effective_model,
                            effective_thinking,
                            Some(native_tid),
                            false,
                            err,
                            now,
                        );
                    } else {
                        self.handle_codex_steer_error(thread, err, now);
                    }
                    return;
                }
            };
            let result_tx = self.async_result_tx.clone();
            let thread_owned = thread.clone();
            let content_owned = content.to_string();
            let handle = thread::Builder::new()
                .name("codex-turn-steer".to_string())
                .spawn(move || {
                    let res = rpc.turn_steer(&native_tid, &expected_turn_id, input_items);
                    let _ = result_tx.send(WorkerAsyncResult::CodexTurnSteered {
                        thread: thread_owned,
                        native_tid,
                        expected_turn_id,
                        content: content_owned,
                        images,
                        effective_model,
                        effective_thinking,
                        submitted_at,
                        result: res,
                    });
                })
                .expect("failed to spawn codex-turn-steer worker");
            self.codex_dispatch_workers.push(handle);
            return;
        }

        // M4-01 guard: enforce at most 1 pending turn launch per local thread to prevent
        // cross-turn interleaving under concurrent dispatch or rapid retries.
        if self.pending_turn_launches.has_pending(&thread.id) {
            let watch_failure_action = self.revert_in_flight_watch_wake_to_pending(
                &thread.id,
                "父会话已有正在启动的 Codex 回合",
                now,
            );
            if watch_failure_action == WatchWakeFailureAction::NotAWatchWake {
                self.persist_and_emit_notice(
                    &thread.id,
                    "codex-launch-guard",
                    "当前会话已有正在启动的 Codex 回合，已拒绝并发重复启动以防串轮。".to_string(),
                    now,
                );
            }
            return;
        }

        let rpc = match self.ensure_codex_client().and_then(CodexClient::rpc_handle) {
            Ok(rpc) => rpc,
            Err(err) => {
                self.handle_codex_dispatch_error(
                    thread,
                    content,
                    &images,
                    effective_model,
                    effective_thinking,
                    None,
                    false,
                    err,
                    now,
                );
                return;
            }
        };

        let launch = match self
            .pending_turn_launches
            .begin_launch(&thread.id, rpc.connection_generation())
        {
            Ok(token) => token,
            Err(_) => {
                let watch_failure_action = self.revert_in_flight_watch_wake_to_pending(
                    &thread.id,
                    "父会话已有正在启动的 Codex 回合",
                    now,
                );
                if watch_failure_action == WatchWakeFailureAction::NotAWatchWake {
                    self.persist_and_emit_notice(
                        &thread.id,
                        "codex-launch-guard",
                        "当前会话已有正在启动的 Codex 回合，已拒绝并发重复启动以防串轮。".to_string(),
                        now,
                    );
                }
                return;
            }
        };
        if let Some(wake) = self.in_flight_watch_wakes.get_mut(&thread.id) {
            wake.codex_launch_id = Some(launch.launch_id);
        }

        let existing_native = thread.native_session_id.clone();
        let already_attached = existing_native
            .as_ref()
            .is_some_and(|id| self.attached_native_threads.contains(id));

        let effective_content =
            self.apply_worktree_forbid_prompt_prefix(&thread.id, &thread.workspace_id, content);

        if already_attached && let Some(native_tid) = existing_native {
            self.spawn_codex_turn_start(
                rpc,
                thread.clone(),
                native_tid,
                effective_content,
                images,
                effective_model,
                effective_thinking,
                effort,
                cwd,
                launch,
            );
            return;
        }

        // Non-blocking Phase 1: run `thread/start` or `thread/resume` off the CoreWorker loop
        // so inbound `item/tool/call`, approvals, and control-plane `oneshot` calls never deadlock.
        let policy = self.resolve_codex_permission_policy(thread);
        let approval_policy = policy.approval_policy_owned();
        let approvals_reviewer = policy.approvals_reviewer_owned();
        let sandbox = policy.sandbox_start_owned();
        let result_tx = self.async_result_tx.clone();
        let thread_owned = thread.clone();
        let content_owned = effective_content;
        let model_for_rpc = effective_model.clone();
        let cwd_for_rpc = cwd.clone();
        let handle = thread::Builder::new()
            .name("codex-thread-prepare".to_string())
            .spawn(move || {
                let res = match existing_native {
                    Some(native_id) => {
                        let resume_req = ThreadResumeRequest {
                            thread_id: native_id.clone(),
                            cwd: cwd_for_rpc,
                            model: model_for_rpc,
                            exclude_turns: true,
                            approval_policy,
                            approvals_reviewer,
                            sandbox,
                        };
                        let resumed_res = match rpc.thread_resume(&resume_req) {
                            Ok(resumed) => Ok(resumed),
                            Err(err) => {
                                let kind = classify_codex_resume_error(&err, &native_id);
                                match kind {
                                    CodexResumeErrorKind::Archived => {
                                        match rpc.thread_unarchive(&native_id) {
                                            Ok(_) => rpc.thread_resume(&resume_req).map_err(|retry_err| {
                                                let retry_kind =
                                                    classify_codex_resume_error(&retry_err, &native_id);
                                                HarnessError {
                                                    message: format_codex_resume_error_message(
                                                        retry_kind,
                                                        &retry_err,
                                                    ),
                                                    rpc_code: retry_err.rpc_code,
                                                }
                                            }),
                                            Err(uerr)
                                                if is_codex_already_unarchived_error(&uerr) =>
                                            {
                                                rpc.thread_resume(&resume_req).map_err(|retry_err| {
                                                    let retry_kind = classify_codex_resume_error(
                                                        &retry_err,
                                                        &native_id,
                                                    );
                                                    HarnessError {
                                                        message: format_codex_resume_error_message(
                                                            retry_kind,
                                                            &retry_err,
                                                        ),
                                                        rpc_code: retry_err.rpc_code,
                                                    }
                                                })
                                            }
                                            Err(uerr) => Err(HarnessError {
                                                message: format_codex_resume_error_message(
                                                    CodexResumeErrorKind::Archived,
                                                    &uerr,
                                                ),
                                                rpc_code: uerr.rpc_code,
                                            }),
                                        }
                                    }
                                    CodexResumeErrorKind::ActiveWriter
                                    | CodexResumeErrorKind::Closing => {
                                        thread::sleep(Duration::from_millis(300));
                                        rpc.thread_resume(&resume_req).map_err(|retry_err| {
                                            let retry_kind =
                                                classify_codex_resume_error(&retry_err, &native_id);
                                            let effective_kind = if retry_kind
                                                == CodexResumeErrorKind::Other
                                            {
                                                kind
                                            } else {
                                                retry_kind
                                            };
                                            HarnessError {
                                                message: format_codex_resume_error_message(
                                                    effective_kind,
                                                    &retry_err,
                                                ),
                                                rpc_code: retry_err.rpc_code,
                                            }
                                        })
                                    }
                                    CodexResumeErrorKind::NoRollout => Err(HarnessError {
                                        message: format_codex_resume_error_message(
                                            CodexResumeErrorKind::NoRollout,
                                            &err,
                                        ),
                                        rpc_code: err.rpc_code,
                                    }),
                                    CodexResumeErrorKind::Other => Err(err),
                                }
                            }
                        };
                        resumed_res.map(|resumed| {
                            let latency_ms = submitted_at.elapsed().as_millis() as u64;
                            CodexPreparedThread {
                                native_tid: resumed.thread_id.clone(),
                                cold_resume_info: Some((resumed.thread_id, latency_ms)),
                                newly_started: false,
                                reported_permission_mode: resumed.reported_permission_mode,
                            }
                        })
                    }
                    None => rpc
                        .thread_start(&ThreadStartRequest {
                            cwd: cwd_for_rpc,
                            model: model_for_rpc,
                            approval_policy,
                            approvals_reviewer,
                            sandbox,
                            dynamic_tools: default_workbench_dynamic_tools(),
                        })
                        .map(|started| CodexPreparedThread {
                            native_tid: started.thread_id,
                            cold_resume_info: None,
                            newly_started: true,
                            reported_permission_mode: started.reported_permission_mode,
                        }),
                };
                let _ = result_tx.send(WorkerAsyncResult::CodexThreadPrepared {
                    thread: thread_owned,
                    content: content_owned,
                    images,
                    effective_model,
                    effective_thinking,
                    effort,
                    cwd,
                    launch,
                    result: res,
                });
            })
            .expect("failed to spawn codex-thread-prepare worker");
        self.codex_dispatch_workers.push(handle);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_codex_turn_start(
        &mut self,
        rpc: CodexRpcHandle,
        thread: ThreadSummary,
        native_tid: String,
        content: String,
        images: Vec<ImageAttachment>,
        effective_model: Option<String>,
        effective_thinking: Option<ThinkingLevel>,
        effort: Option<String>,
        cwd: Option<String>,
        launch: PendingTurnLaunch,
    ) {
        let local_images =
            match resolve_validated_local_image_paths(self.db.attachments_dir(), &images) {
                Ok(paths) => paths,
                Err(err) => {
                    let live_gen = self
                        .codex_client
                        .as_ref()
                        .map_or(0, CodexClient::connection_generation);
                    self.pending_turn_launches
                        .complete(&thread.id, launch, live_gen);
                    self.handle_codex_dispatch_error(
                        &thread,
                        &content,
                        &images,
                        effective_model,
                        effective_thinking,
                        Some(native_tid),
                        false,
                        err,
                        unix_epoch_ms(),
                    );
                    return;
                }
            };
        let image_sha256s: Vec<String> = images.iter().map(|img| img.sha256.clone()).collect();

        self.codex_hosted_threads.insert(thread.id.clone());
        self.interrupting_turns.remove(&thread.id);
        self.native_to_local_thread
            .insert(native_tid.clone(), thread.id.clone());

        let metrics = TurnMetrics {
            elapsed_secs: Some(0),
            context_used_tokens: thread.turn_metrics.context_used_tokens,
            context_window_tokens: thread.turn_metrics.context_window_tokens,
        };
        let initial_summary = "Codex 正在思考与执行…".to_string();
        // Pre-register `active_turns` BEFORE `turn/start` returns so early `turn/started` /
        // streaming notifications emitted by the reader thread immediately map to this turn.
        // Defer emitting `ThreadStateUpdated(Running)` until `turn_id` is confirmed by either
        // `CodexTurnStarted` or `CodexEvent::TurnStarted`.
        self.active_turns.insert(
            thread.id.clone(),
            ActiveCodexTurn {
                connection_generation: launch.connection_generation,
                launch_id: launch.launch_id,
                native_thread_id: native_tid.clone(),
                turn_id: String::new(),
                prompt_text: content.clone(),
                images: images.clone(),
                image_sha256s,
                model_id: effective_model.clone(),
                thinking_level: effective_thinking,
                started_at: Instant::now(),
                first_output_at: None,
                last_elapsed_secs: 0,
                last_action_summary: initial_summary,
                turn_metrics: metrics,
                in_flight_text: HashMap::new(),
                in_flight_reasoning: HashMap::new(),
                in_flight_tool_output: HashMap::new(),
                pending_file_previews: HashMap::new(),
                confirmed_file_changes: Vec::new(),
            },
        );
        self.record_child_turn_activity(&thread.id);

        let result_tx = self.async_result_tx.clone();
        if let Some(wake) = self.in_flight_watch_wakes.get_mut(&thread.id)
            && wake.codex_launch_id.is_none_or(|lid| lid == launch.launch_id)
        {
            wake.dispatch_attempted = true;
        }
        let policy = self.resolve_codex_permission_policy(&thread);
        let req = TurnStartRequest {
            thread_id: native_tid.clone(),
            input_text: content.clone(),
            local_images,
            model: effective_model.clone(),
            effort,
            cwd,
            approval_policy: policy.approval_policy_owned(),
            approvals_reviewer: policy.approvals_reviewer_owned(),
            sandbox_policy: policy.turn_sandbox_policy,
        };
        let handle = thread::Builder::new()
            .name("codex-turn-start".to_string())
            .spawn(move || {
                let res = rpc.turn_start(&req);
                let _ = result_tx.send(WorkerAsyncResult::CodexTurnStarted {
                    thread,
                    native_tid,
                    content,
                    images,
                    effective_model,
                    effective_thinking,
                    launch,
                    result: res,
                });
            })
            .expect("failed to spawn codex-turn-start worker");
        self.codex_dispatch_workers.push(handle);
    }

    /// Records a non-fatal `turn/steer` error while an active Codex turn is still running
    /// without marking the thread `Idle` or terminating any active delegation (`WO-093`, `B4`).
    pub(super) fn handle_codex_steer_error(
        &mut self,
        thread: &ThreadSummary,
        err: HarnessError,
        now: i64,
    ) {
        let _ = self.db.append_journal_event(
            Some(&thread.id),
            "codex.turn.steer_error",
            &serde_json::json!({ "message": err.message }).to_string(),
            now,
        );
        self.persist_and_emit_notice(
            &thread.id,
            "codex-steer-err",
            format!("Codex 插话失败（当前回合继续执行）：{}", err.message),
            now,
        );
        self.emit(CoreEvent::Error {
            operation: "CodexTurnSteer".into(),
            message: err.message,
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_codex_dispatch_error(
        &mut self,
        thread: &ThreadSummary,
        content: &str,
        images: &[ImageAttachment],
        effective_model: Option<String>,
        effective_thinking: Option<ThinkingLevel>,
        established_native_tid: Option<String>,
        turn_start_attempted: bool,
        err: HarnessError,
        now: i64,
    ) {
        self.clear_child_turn_activity(&thread.id);
        self.on_long_session_compaction_finished(&thread.id, false, now);
        let idle = ThreadRunState::Idle;
        let _ = self.db.update_thread_state_and_metrics(
            &thread.id,
            &idle,
            &thread.turn_metrics,
            now,
        );
        self.emit(CoreEvent::ThreadStateUpdated {
            thread_id: thread.id.clone(),
            state: idle,
            turn_metrics: thread.turn_metrics.clone(),
        });
        // M1-09: if stdio disconnected while `turn/start` was in flight, never blindly
        // auto-resend; record a `PendingDisconnectCheck` so `thread/read` reconciles first.
        let watch_failure_action =
            if turn_start_attempted && is_unknown_acceptance_transport_error(&err) {
                self.fail_in_flight_watch_wake_undeliverable(
                    &thread.id,
                    &format!(
                        "Codex 唤醒派发途中连接异常，受理未知（未自动重发）：{}",
                        err.message
                    ),
                    now,
                );
                WatchWakeFailureAction::NotAWatchWake
            } else {
                self.revert_in_flight_watch_wake_to_pending(&thread.id, &err.message, now)
            };
        if turn_start_attempted
            && is_transport_disconnect_error(&err)
            && let Some(native_tid) = established_native_tid
        {
            let check = PendingDisconnectCheck {
                thread_id: thread.id.clone(),
                native_session_id: native_tid.clone(),
                prompt_text: content.to_string(),
                image_sha256s: images.iter().map(|img| img.sha256.clone()).collect(),
                images: images.to_vec(),
                expected_turn_id: None,
                prior_turn_id: self.last_completed_turn_ids.get(&thread.id).cloned(),
                model_id: effective_model,
                thinking_level: effective_thinking,
                disconnect_reason: err.message.clone(),
            };
            self.record_delegation_unknown_dispatch_for_child(&thread.id, &err.message, now);
            self.pending_disconnect_checks
                .insert(thread.id.clone(), check);
            let _ = self.db.append_journal_event(
                Some(&thread.id),
                "codex.disconnect.check_pending",
                &serde_json::json!({
                    "native_session_id": native_tid,
                    "expected_turn_id": serde_json::Value::Null,
                    "reason": err.message,
                })
                .to_string(),
                now,
            );
            self.persist_and_emit_notice(
                &thread.id,
                "codex-disconnect-check",
                format!(
                    "Codex 在派发回合途中连接断开（{}），未自动重发；请点击「核对并恢复」查询原生记录确认是否已受理。",
                    err.message
                ),
                now,
            );
            self.emit(CoreEvent::DisconnectCheckPending {
                thread_id: thread.id.clone(),
                native_session_id: native_tid,
                prompt_text: content.to_string(),
                expected_turn_id: None,
                reason: err.message,
            });
            self.shutdown_codex();
            self.sample_and_emit_memory();
            return;
        }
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
        if watch_failure_action == WatchWakeFailureAction::NotAWatchWake {
            let ts = crate::store::format_transcript_timestamp_label(now, now);
            let notice = TranscriptItem::system_notice(
                self.next_notice_id("codex-err"),
                format!("Codex 启动/派发失败：{}", err.message),
                ts,
            );
            if let Ok(item_seq) = self.db.append_transcript_item(&thread.id, &notice, now) {
                self.emit(CoreEvent::TranscriptItemAppended {
                    thread_id: thread.id.clone(),
                    item: SequencedTranscriptItem {
                        item_seq,
                        item: notice,
                    },
                });
            }
        }
        self.emit(CoreEvent::Error {
            operation: "CodexSubmitPrompt".into(),
            message: err.message,
        });
    }

    pub(super) fn resolve_local_thread_id(&mut self, native_thread_id: &str) -> Option<String> {
        if let Some(local) = self.native_to_local_thread.get(native_thread_id) {
            return Some(local.clone());
        }
        if native_thread_id.is_empty() {
            return None;
        }
        if let Ok(Some(local)) = self.db.find_thread_id_by_native_session(native_thread_id) {
            self.native_to_local_thread
                .insert(native_thread_id.to_string(), local.clone());
            return Some(local);
        }
        None
    }

    pub(super) fn handle_codex_disconnect(&mut self, reason: String, recent_stderr: Vec<String>, now: i64) {
        let mut affected_threads: HashSet<String> = self.active_turns.keys().cloned().collect();
        for tid in self.pending_turn_launches.clear() {
            affected_threads.insert(tid);
        }
        for pending in self.pending_server_requests.values() {
            affected_threads.insert(pending.local_thread_id.clone());
        }
        let codex_watch_parents: Vec<String> = self
            .in_flight_watch_wakes
            .iter()
            .filter(|(_, w)| w.harness == HarnessKind::Codex)
            .map(|(tid, _)| tid.clone())
            .collect();
        for tid in codex_watch_parents {
            self.handle_in_flight_watch_wake_on_disconnect(&tid, "Codex", &reason, now);
        }
        self.pending_server_requests.clear();
        self.cancelled_codex_turns.clear();
        self.codex_cancelled_unconfirmed_launches.clear();
        let remaining_turns = std::mem::take(&mut self.active_turns);
        let disconnecting_auto_compacts: Vec<String> = affected_threads.iter().cloned().collect();
        for tid in disconnecting_auto_compacts {
            self.on_long_session_compaction_finished(&tid, false, now);
        }

        let suffix = if recent_stderr.is_empty() {
            String::new()
        } else {
            format!("（{}）", recent_stderr.join(" ; "))
        };

        let full_reason = format!("{reason}{suffix}");
        let mut pending_checks_to_emit = Vec::new();

        for local_tid in affected_threads {
            self.clear_child_turn_activity(&local_tid);
            let settled_ids =
                self.settle_thread_pending_interactions(&local_tid, "已随进程断开结清", now);
            self.settle_running_tools_for_thread(&local_tid, now);
            let turn_opt = remaining_turns.get(&local_tid);
            let metrics = turn_opt
                .map(|t| t.turn_metrics.clone())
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
            let settled_note = if settled_ids.is_empty() {
                String::new()
            } else {
                format!("，已自动结清 {} 项挂起交互", settled_ids.len())
            };

            // M1-09 / V3-14: record an in-flight turn (text and/or image-only) for `thread/read`
            // native reconciliation instead of blindly auto-resending after abnormal disconnect.
            if let Some(turn) = turn_opt
                && !turn.native_thread_id.trim().is_empty()
                && (!turn.prompt_text.trim().is_empty() || !turn.image_sha256s.is_empty())
            {
                let check = PendingDisconnectCheck {
                    thread_id: local_tid.clone(),
                    native_session_id: turn.native_thread_id.clone(),
                    prompt_text: turn.prompt_text.clone(),
                    image_sha256s: turn.image_sha256s.clone(),
                    images: turn.images.clone(),
                    expected_turn_id: (!turn.turn_id.trim().is_empty())
                        .then(|| turn.turn_id.clone()),
                    prior_turn_id: self.last_completed_turn_ids.get(&local_tid).cloned(),
                    model_id: turn.model_id.clone(),
                    thinking_level: turn.thinking_level,
                    disconnect_reason: full_reason.clone(),
                };
                self.pending_disconnect_checks
                    .insert(local_tid.clone(), check.clone());
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "codex.disconnect.check_pending",
                    &serde_json::json!({
                        "native_session_id": check.native_session_id,
                        "expected_turn_id": check.expected_turn_id,
                        "reason": full_reason,
                    })
                    .to_string(),
                    now,
                );
                self.persist_and_emit_notice(
                    &local_tid,
                    "codex-disconnected",
                    format!(
                        "Codex 连接已关闭：{full_reason}{settled_note}。未自动重发本次回合，请点击「核对并恢复」查询原生记录确认状态。"
                    ),
                    now,
                );
                pending_checks_to_emit.push(check);
            } else {
                self.persist_and_emit_notice(
                    &local_tid,
                    "codex-disconnected",
                    format!("Codex 连接已关闭：{full_reason}{settled_note}"),
                    now,
                );
            }
        }
        self.shutdown_codex();
        for check in pending_checks_to_emit {
            self.emit(CoreEvent::DisconnectCheckPending {
                thread_id: check.thread_id,
                native_session_id: check.native_session_id,
                prompt_text: check.prompt_text,
                expected_turn_id: check.expected_turn_id,
                reason: check.disconnect_reason,
            });
        }
        self.sample_and_emit_memory();
        self.emit_reclaim_report(
            ReclaimPhase::Idle,
            Vec::new(),
            "Codex 进程已退出".to_string(),
        );
    }

    pub(super) fn handle_check_disconnect_recovery(&mut self, thread_id: String, now: i64) {
        let Some(check) = self.pending_disconnect_checks.get(&thread_id).cloned() else {
            return;
        };
        if self.codex_lifecycle.is_reclaiming() {
            self.emit(CoreEvent::Error {
                operation: "CheckDisconnectRecovery".into(),
                message: "Codex 空闲回收正在进行中，请等待旧进程完全退出后再核对原生记录"
                    .to_string(),
            });
            return;
        }

        let read_res = self
            .ensure_codex_client()
            .and_then(|client| client.thread_read(&check.native_session_id, true));

        let raw_thread = match read_res {
            Ok(val) => val,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: "CheckDisconnectRecovery".into(),
                    message: format!("查询 Codex 原生记录失败：{}", err.message),
                });
                return;
            }
        };

        let native_turns = parse_codex_thread_read_turns(&raw_thread);
        match reconcile_disconnect_against_native_turns(&check, &native_turns) {
            DisconnectReconcileOutcome::AlreadyAccepted {
                matched_turn_id,
                turn_status,
                missing_items,
                duration_ms,
                error_message,
            } => {
                self.pending_disconnect_checks.remove(&thread_id);
                self.pending_disconnect_retries.remove(&thread_id);
                self.last_completed_turn_ids
                    .insert(thread_id.clone(), matched_turn_id.clone());

                let mut synced_count = 0usize;
                for item in missing_items {
                    if let Ok((seq_item, blob_meta)) =
                        self.db.upsert_transcript_item(&thread_id, &item, now)
                    {
                        synced_count += 1;
                        if let Some(meta) = blob_meta {
                            self.emit(CoreEvent::PayloadBlobStored { meta });
                        }
                        self.emit(CoreEvent::TranscriptItemUpserted {
                            thread_id: thread_id.clone(),
                            item: seq_item,
                        });
                    }
                }

                let mut metrics = self
                    .db
                    .get_thread_metadata(&thread_id, now)
                    .ok()
                    .flatten()
                    .map(|m| m.turn_metrics)
                    .unwrap_or_else(TurnMetrics::empty);
                if let Some(ms) = duration_ms {
                    metrics.elapsed_secs = Some(ms.div_ceil(1000));
                }
                let final_state = match turn_status {
                    CodexTurnStatus::Completed => ThreadRunState::Completed,
                    _ => ThreadRunState::Idle,
                };
                let _ = self
                    .db
                    .update_thread_state_and_metrics(&thread_id, &final_state, &metrics, now);
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: thread_id.clone(),
                    state: final_state,
                    turn_metrics: metrics,
                });

                let mut notice_text = if synced_count > 0 {
                    format!(
                        "原生记录已受理本次回合，已跳过重复发送（已同步 {synced_count} 条缺失结果）。"
                    )
                } else {
                    "原生记录已受理本次回合，已跳过重复发送。".to_string()
                };
                if let Some(err_msg) = error_message.filter(|m| !m.trim().is_empty()) {
                    notice_text.push_str(&format!("（原生回合状态异常：{err_msg}）"));
                }
                let _ = self.db.append_journal_event(
                    Some(&thread_id),
                    "codex.disconnect.reconciled",
                    &serde_json::json!({
                        "matched_turn_id": matched_turn_id,
                        "synced_items": synced_count,
                        "accepted_by_native": true,
                    })
                    .to_string(),
                    now,
                );
                self.persist_and_emit_notice(
                    &thread_id,
                    "codex-recovery-accepted",
                    notice_text.clone(),
                    now,
                );
                self.emit(CoreEvent::DisconnectRecoveryResolved {
                    thread_id,
                    accepted_by_native: true,
                    message: notice_text,
                });
            }
            DisconnectReconcileOutcome::NotFound { reason } => {
                self.pending_disconnect_checks.remove(&thread_id);
                let prompt_text = check.prompt_text.clone();
                self.pending_disconnect_retries
                    .insert(thread_id.clone(), check);
                let _ = self.db.append_journal_event(
                    Some(&thread_id),
                    "codex.disconnect.retry_prompted",
                    &serde_json::json!({
                        "reason": reason,
                    })
                    .to_string(),
                    now,
                );
                self.persist_and_emit_notice(
                    &thread_id,
                    "codex-recovery-not-found",
                    format!("核对原生记录未查到本次回合：{reason}。请确认是否重试发送或放弃。"),
                    now,
                );
                self.emit(CoreEvent::DisconnectRetryPrompt {
                    thread_id,
                    prompt_text,
                    reason,
                });
            }
        }
    }

    pub(super) fn handle_confirm_disconnect_retry(&mut self, thread_id: String, now: i64) {
        let Some(check) = self
            .pending_disconnect_retries
            .remove(&thread_id)
            .or_else(|| self.pending_disconnect_checks.remove(&thread_id))
        else {
            return;
        };
        let Some(thread) = self
            .db
            .get_thread_metadata(&thread_id, now)
            .ok()
            .flatten()
        else {
            self.emit(CoreEvent::Error {
                operation: "ConfirmDisconnectRetry".into(),
                message: format!("thread '{thread_id}' not found"),
            });
            return;
        };

        self.emit(CoreEvent::DisconnectRecoveryResolved {
            thread_id: thread_id.clone(),
            accepted_by_native: false,
            message: "用户已确认重试发送".to_string(),
        });
        self.persist_and_emit_notice(
            &thread_id,
            "codex-recovery-retry",
            "已按用户确认重试发送断连前的未受理消息…".to_string(),
            now,
        );

        let queued_prompt = QueuedCodexPrompt {
            thread: thread.clone(),
            content: check.prompt_text,
            images: check.images,
            model_id: check.model_id,
            thinking_level: check.thinking_level,
            submitted_at: Instant::now(),
        };
        match self.codex_lifecycle.enqueue_prompt(queued_prompt) {
            PromptEnqueueAction::DispatchNow(prompt) => {
                self.dispatch_codex_prompt(
                    &prompt.thread,
                    &prompt.content,
                    prompt.images,
                    prompt.model_id,
                    prompt.thinking_level,
                    prompt.submitted_at,
                );
            }
            PromptEnqueueAction::QueuedDuringReclaim { queue_len } => {
                let waiting_state = ThreadRunState::Running {
                    action_summary: "等待空闲进程回收完成，即将重试发送…".to_string(),
                };
                let metrics = thread.turn_metrics.clone();
                let _ = self.db.update_thread_state_and_metrics(
                    &thread.id,
                    &waiting_state,
                    &metrics,
                    now,
                );
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: thread.id,
                    state: waiting_state,
                    turn_metrics: metrics,
                });
                self.emit_reclaim_report(
                    ReclaimPhase::Reclaiming,
                    Vec::new(),
                    format!("回收中已暂存 {queue_len} 条消息，待旧进程归零后恢复并发送…"),
                );
            }
        }
    }

    pub(super) fn handle_dismiss_disconnect_retry(&mut self, thread_id: String, now: i64) {
        let had_pending = self.pending_disconnect_checks.remove(&thread_id).is_some()
            | self.pending_disconnect_retries.remove(&thread_id).is_some();
        if !had_pending {
            return;
        }
        self.persist_and_emit_notice(
            &thread_id,
            "codex-recovery-dismissed",
            "已放弃重试发送断连前的未确认消息。".to_string(),
            now,
        );
        self.emit(CoreEvent::DisconnectRecoveryResolved {
            thread_id,
            accepted_by_native: false,
            message: "已放弃重试发送".to_string(),
        });
    }

    /// Best-effort stops in-flight Codex work for `local_tid`, cleans local runtime trackers,
    /// and invokes native `thread/archive` when a Codex client is active (`WO-007`).
    ///
    /// Never blocks or fails local archiving; returns `true` when the native `thread/archive` RPC succeeded.
    pub(super) fn best_effort_codex_archive_thread(
        &mut self,
        local_tid: &str,
        native_sid: Option<&str>,
        now: i64,
    ) -> bool {
        let _ = self.pending_turn_launches.cancel(local_tid);
        let active_turn = self.active_turns.remove(local_tid);
        self.clear_child_turn_activity(local_tid);
        if let Some(ref turn) = active_turn {
            if !turn.turn_id.trim().is_empty() {
                self.cancelled_codex_turns
                    .entry(local_tid.to_string())
                    .or_default()
                    .insert(turn.turn_id.clone());
            } else {
                *self
                    .codex_cancelled_unconfirmed_launches
                    .entry(local_tid.to_string())
                    .or_insert(0) += 1;
            }
        }
        let _ = self
            .codex_lifecycle
            .remove_queued_prompts(|p| p.thread.id == local_tid);
        let _ = self.shared.remove_deferred_codex_prompts(local_tid);
        let pending_ids: Vec<String> = self
            .pending_server_requests
            .iter()
            .filter(|(_, p)| p.local_thread_id == local_tid)
            .map(|(iid, _)| iid.clone())
            .collect();
        for interaction_id in pending_ids {
            if let Some(pending) = self.pending_server_requests.remove(&interaction_id)
                && let Some(ref client) = self.codex_client
            {
                let _ = client.reply_server_request(
                    &pending.request_key,
                    pending.request.build_cancel_response("会话已归档，待确认项已自动结清"),
                );
            }
        }
        if let Some(ref turn) = active_turn
            && !turn.turn_id.trim().is_empty()
            && let Some(ref client) = self.codex_client
        {
            let _ = client.turn_interrupt(&turn.native_thread_id, &turn.turn_id);
        }
        self.interrupting_turns.remove(local_tid);
        self.compacting_threads.remove(local_tid);
        self.active_background_tasks.remove(local_tid);
        self.pending_disconnect_checks.remove(local_tid);
        self.pending_disconnect_retries.remove(local_tid);
        self.codex_hosted_threads.remove(local_tid);

        let clean_native = native_sid.map(str::trim).filter(|s| !s.is_empty());
        if let Some(sid) = clean_native {
            self.attached_native_threads.remove(sid);
            self.native_to_local_thread.remove(sid);
        }

        let Some(sid) = clean_native else {
            return false;
        };
        let Some(ref client) = self.codex_client else {
            return false;
        };
        match client.thread_archive(sid) {
            Ok(_) => {
                let _ = self.db.append_journal_event(
                    Some(local_tid),
                    "codex.thread.archived",
                    &serde_json::json!({ "native_session_id": sid, "synced": true }).to_string(),
                    now,
                );
                true
            }
            Err(err) => {
                let _ = self.db.append_journal_event(
                    Some(local_tid),
                    "codex.thread.archive_failed",
                    &serde_json::json!({
                        "native_session_id": sid,
                        "synced": false,
                        "error": err.message,
                    })
                    .to_string(),
                    now,
                );
                false
            }
        }
    }

    /// Best-effort invokes Codex native `thread/unarchive` when a Codex client is active (`WO-007`).
    pub(super) fn best_effort_codex_unarchive_thread(&self, native_sid: Option<&str>) -> bool {
        let Some(sid) = native_sid.map(str::trim).filter(|s| !s.is_empty()) else {
            return false;
        };
        let Some(ref client) = self.codex_client else {
            return false;
        };
        client.thread_unarchive(sid).is_ok()
    }

    /// Gracefully detaches a single Codex thread's native session mappings for seamless native
    /// session relay (`WO-126`) without affecting the shared `CodexClient` or any other thread.
    pub(super) fn detach_codex_session_for_relay(
        &mut self,
        local_tid: &str,
        native_sid: Option<&str>,
        now: i64,
    ) {
        self.codex_hosted_threads.remove(local_tid);
        self.compacting_threads.remove(local_tid);
        self.interrupting_turns.remove(local_tid);
        self.active_background_tasks.remove(local_tid);
        self.pending_disconnect_checks.remove(local_tid);
        self.pending_disconnect_retries.remove(local_tid);
        self.last_completed_turn_ids.remove(local_tid);
        self.codex_last_billed_totals.remove(local_tid);

        let mut detached_sids: Vec<String> = self
            .native_to_local_thread
            .iter()
            .filter(|(_, tid)| tid.as_str() == local_tid)
            .map(|(sid, _)| sid.clone())
            .collect();
        if let Some(sid) = native_sid.map(str::trim).filter(|s| !s.is_empty())
            && !detached_sids.iter().any(|existing| existing == sid)
        {
            detached_sids.push(sid.to_string());
        }
        for sid in &detached_sids {
            self.attached_native_threads.remove(sid);
            self.native_to_local_thread.remove(sid);
        }
        if !detached_sids.is_empty() {
            let _ = self.db.append_journal_event(
                Some(local_tid),
                "codex.thread.seamless_relay_detached",
                &serde_json::json!({ "detached_native_session_ids": detached_sids }).to_string(),
                now,
            );
        }
    }

    /// Best-effort invokes Codex native `thread/name/set` when a Codex client is active (`WO-007`).
    pub(super) fn best_effort_codex_rename_thread(
        &self,
        native_sid: Option<&str>,
        title: &str,
    ) -> bool {
        let Some(sid) = native_sid.map(str::trim).filter(|s| !s.is_empty()) else {
            return false;
        };
        let Some(ref client) = self.codex_client else {
            return false;
        };
        client.thread_name_set(sid, title).is_ok()
    }
}
