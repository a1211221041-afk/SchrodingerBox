//! Core worker main event loop, timer ticks, telemetry sampling, and async result dispatch.

use super::*;

impl CoreWorker {
    pub(super) fn sample_and_emit_memory(&mut self) {
        use crate::process::memory::{EngineJobGroup, ProcessBucket};

        let mut groups: Vec<EngineJobGroup> = Vec::new();
        if let Some(client) = self.codex_client.as_ref() {
            match client.alive_pids() {
                Ok(alive) => {
                    groups.push(EngineJobGroup {
                        engine: ProcessBucket::Codex,
                        root_pid: client.root_pid(),
                        job_pids: alive,
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: "SampleMemoryTelemetry".into(),
                        message: format!("查询 Job Object 存活子进程失败：{}", err.message),
                    });
                    return;
                }
            }
        }
        for pi_client in self.pi_clients.values() {
            match pi_client.alive_pids_result() {
                Ok(alive) => {
                    groups.push(EngineJobGroup {
                        engine: ProcessBucket::Pi,
                        root_pid: pi_client.root_pid(),
                        job_pids: alive,
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: "SampleMemoryTelemetry".into(),
                        message: format!("查询 Pi Job Object 存活子进程失败：{}", err.message),
                    });
                    return;
                }
            }
        }
        for agy_client in self.agy_clients.values() {
            match agy_client.alive_pids() {
                Ok(alive) => {
                    groups.push(EngineJobGroup {
                        engine: ProcessBucket::Agy,
                        root_pid: agy_client.root_pid(),
                        job_pids: alive,
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: "SampleMemoryTelemetry".into(),
                        message: format!("查询 agy Job Object 存活子进程失败：{}", err.message),
                    });
                    return;
                }
            }
        }
        if let Ok((telemetry, breakdown)) = self.memory_sampler.sample_engines(&groups) {
            self.last_memory_sample_at = Instant::now();
            self.shared.set_latest_memory_breakdown(breakdown);
            self.emit(CoreEvent::MemoryTelemetryUpdated(telemetry));
        }
    }

    pub(super) fn current_codex_alive_child_count(&self) -> Result<usize, crate::process::JobError> {
        match self.codex_client.as_ref() {
            Some(client) => client.alive_pids().map(|pids| pids.len()),
            None => Ok(0),
        }
    }

    pub(super) fn current_pi_alive_child_count(&self) -> Result<usize, crate::process::JobError> {
        let mut pids = HashSet::new();
        for client in self.pi_clients.values() {
            for pid in client.alive_pids_result()? {
                pids.insert(pid);
            }
        }
        Ok(pids.len())
    }

    pub(super) fn current_agy_alive_child_count(&self) -> Result<usize, crate::process::JobError> {
        let mut pids = HashSet::new();
        for client in self.agy_clients.values() {
            for pid in client.alive_pids()? {
                pids.insert(pid);
            }
        }
        Ok(pids.len())
    }

    pub(super) fn total_pi_queued_prompts(&self) -> usize {
        self.pi_lifecycles
            .values()
            .map(ProcessLifecycleQueue::queued_prompt_count)
            .sum()
    }

    pub(super) fn total_agy_queued_prompts(&self) -> usize {
        self.agy_lifecycles
            .values()
            .map(ProcessLifecycleQueue::queued_prompt_count)
            .sum()
    }

    pub(super) fn tick_timers(&mut self) {
        let now = unix_epoch_ms();
        let mut metrics_updates = Vec::new();
        for (local_tid, turn) in &mut self.active_turns {
            let elapsed = turn.started_at.elapsed().as_secs();
            if elapsed > turn.last_elapsed_secs {
                turn.last_elapsed_secs = elapsed;
                turn.turn_metrics.elapsed_secs = Some(elapsed);
                metrics_updates.push((local_tid.clone(), turn.turn_metrics.clone()));
            }
        }
        for (local_tid, turn) in &mut self.active_pi_turns {
            let elapsed = turn.started_at.elapsed().as_secs();
            if elapsed > turn.last_elapsed_secs {
                turn.last_elapsed_secs = elapsed;
                turn.turn_metrics.elapsed_secs = Some(elapsed);
                metrics_updates.push((local_tid.clone(), turn.turn_metrics.clone()));
            }
        }
        for (local_tid, turn) in &mut self.active_agy_turns {
            let elapsed = turn.started_at.elapsed().as_secs();
            if elapsed > turn.last_elapsed_secs {
                turn.last_elapsed_secs = elapsed;
                turn.turn_metrics.elapsed_secs = Some(elapsed);
                metrics_updates.push((local_tid.clone(), turn.turn_metrics.clone()));
            }
        }
        for (tid, metrics) in metrics_updates {
            let _ = self.db.update_thread_turn_metrics(&tid, &metrics, now);
            self.emit(CoreEvent::TurnMetricsUpdated {
                thread_id: tid,
                turn_metrics: metrics,
            });
        }

        self.tick_agy_background_and_wake_observers(now);
        let _ = expire_timed_out_watches(&mut self.db, now);
        self.drain_all_pending_watches(now);
        self.check_stalled_child_threads(now);
        self.check_pi_auto_idle_reclaim(now);
        self.check_agy_auto_idle_reclaim(now);

        if (self.codex_client.is_some()
            || !self.pi_clients.is_empty()
            || !self.agy_clients.is_empty())
            && self.last_memory_sample_at.elapsed() >= ACTIVE_MEMORY_POLL_INTERVAL
        {
            self.sample_and_emit_memory();
        }
    }

    pub(super) fn handle_worker_async_result(&mut self, result: WorkerAsyncResult, now: i64) {
        self.prune_finished_dispatch_workers();
        let live_generation = self
            .codex_client
            .as_ref()
            .map(CodexClient::connection_generation)
            .unwrap_or(0);

        match result {
            WorkerAsyncResult::CodexThreadPrepared {
                thread,
                content,
                images,
                effective_model,
                effective_thinking,
                effort,
                cwd,
                launch,
                result,
            } => {
                if !self
                    .pending_turn_launches
                    .is_current(&thread.id, launch, live_generation)
                {
                    // Stale callback from a cancelled launch or superseded Codex process generation.
                    return;
                }
                match result {
                    Ok(prepared) => {
                        if prepared.newly_started {
                            let _ = self.db.update_thread_native_session(
                                &thread.id,
                                Some(&prepared.native_tid),
                                now,
                            );
                            let _ = self.db.append_journal_event(
                                Some(&thread.id),
                                "codex.thread.started",
                                &serde_json::json!({
                                    "native_session_id": prepared.native_tid,
                                    "reported_permission_mode": prepared.reported_permission_mode,
                                })
                                .to_string(),
                                now,
                            );
                            self.emit(CoreEvent::NativeSessionUpdated {
                                thread_id: thread.id.clone(),
                                native_session_id: Some(prepared.native_tid.clone()),
                            });
                        }
                        self.attached_native_threads
                            .insert(prepared.native_tid.clone());
                        if let Some((resumed_id, latency_ms)) = prepared.cold_resume_info {
                            self.last_resume_latency_ms = Some(latency_ms);
                            self.last_resumed_session_id = Some(resumed_id.clone());
                            let _ = self.db.append_journal_event(
                                Some(&thread.id),
                                "codex.thread.resumed",
                                &serde_json::json!({
                                    "native_session_id": resumed_id,
                                    "resume_latency_ms": latency_ms,
                                    "reported_permission_mode": prepared.reported_permission_mode,
                                })
                                .to_string(),
                                now,
                            );
                            self.emit_reclaim_report(
                                ReclaimPhase::Idle,
                                Vec::new(),
                                format!("已恢复原会话（冷续耗时 {latency_ms} ms）"),
                            );
                        }
                        let Some(rpc) = self
                            .codex_client
                            .as_ref()
                            .and_then(|c| c.rpc_handle().ok())
                        else {
                            self.pending_turn_launches
                                .complete(&thread.id, launch, live_generation);
                            self.handle_codex_dispatch_error(
                                &thread,
                                &content,
                                &images,
                                effective_model,
                                effective_thinking,
                                Some(prepared.native_tid),
                                false,
                                HarnessError::new("codex stdio client is shut down"),
                                now,
                            );
                            return;
                        };
                        self.spawn_codex_turn_start(
                            rpc,
                            thread,
                            prepared.native_tid,
                            content,
                            images,
                            effective_model,
                            effective_thinking,
                            effort,
                            cwd,
                            launch,
                        );
                    }
                    Err(err) => {
                        self.pending_turn_launches
                            .complete(&thread.id, launch, live_generation);
                        self.handle_codex_dispatch_error(
                            &thread,
                            &content,
                            &images,
                            effective_model,
                            effective_thinking,
                            thread.native_session_id.clone(),
                            false,
                            err,
                            now,
                        );
                    }
                }
            }
            WorkerAsyncResult::CodexTurnStarted {
                thread,
                native_tid,
                content,
                images,
                effective_model,
                effective_thinking,
                launch,
                result,
            } => {
                if !self
                    .pending_turn_launches
                    .complete(&thread.id, launch, live_generation)
                {
                    if let Some(count) = self
                        .codex_cancelled_unconfirmed_launches
                        .get_mut(&thread.id)
                    {
                        *count = count.saturating_sub(1);
                        if *count == 0 {
                            self.codex_cancelled_unconfirmed_launches.remove(&thread.id);
                        }
                    }
                    // Cancelled before `turn/start` replied (e.g. `StopTurn` or reconnect):
                    // record the cancelled turn_id and interrupt any orphan remote turn on the
                    // same generation without mutating any newer active turn.
                    if let Ok(turn) = result
                        && launch.connection_generation == live_generation
                    {
                        let already_completed = !turn.turn_id.trim().is_empty()
                            && self
                                .last_completed_turn_ids
                                .get(&thread.id)
                                .is_some_and(|done_id| done_id == &turn.turn_id);
                        if already_completed {
                            return;
                        }
                        if !turn.turn_id.trim().is_empty() {
                            self.cancelled_codex_turns
                                .entry(thread.id.clone())
                                .or_default()
                                .insert(turn.turn_id.clone());
                            if let Some(active) = self.active_turns.get_mut(&thread.id)
                                && active.launch_id != launch.launch_id
                                && active.turn_id == turn.turn_id
                            {
                                active.turn_id.clear();
                            }
                        }
                        if let Some(rpc) = self
                            .codex_client
                            .as_ref()
                            .and_then(|c| c.rpc_handle().ok())
                        {
                            let tid_bg = native_tid;
                            let turn_id_bg = turn.turn_id;
                            let handle = thread::Builder::new()
                                .name("codex-orphan-interrupt".to_string())
                                .spawn(move || {
                                    let _ = rpc.turn_interrupt(&tid_bg, &turn_id_bg);
                                })
                                .expect("failed to spawn codex-orphan-interrupt worker");
                            self.codex_dispatch_workers.push(handle);
                        }
                    }
                    return;
                }

                match result {
                    Ok(turn) => {
                        let accepted_turn_id = turn.turn_id.clone();
                        let emit_running = if let Some(active) = self.active_turns.get_mut(&thread.id)
                            && active.launch_id == launch.launch_id
                            && active.connection_generation == launch.connection_generation
                            && active.turn_id.is_empty()
                        {
                            active.turn_id = turn.turn_id;
                            Some((
                                ThreadRunState::Running {
                                    action_summary: active.last_action_summary.clone(),
                                },
                                active.turn_metrics.clone(),
                            ))
                        } else {
                            None
                        };
                        if !accepted_turn_id.trim().is_empty() {
                            self.record_child_turn_activity(&thread.id);
                            let acceptance = NativeAcceptanceEvidence::Codex {
                                native_thread_id: native_tid.clone(),
                                turn_id: accepted_turn_id,
                                connection_generation: Some(launch.connection_generation),
                            };
                            self.complete_in_flight_watch_wake_delivered(
                                &thread.id,
                                &acceptance,
                                now,
                            );
                            self.record_delegation_accepted_for_child(
                                &thread.id,
                                acceptance,
                                now,
                            );
                        }
                        if let Some((running, metrics)) = emit_running {
                            let _ = self.db.update_thread_state_and_metrics(
                                &thread.id,
                                &running,
                                &metrics,
                                now,
                            );
                            self.emit(CoreEvent::ThreadStateUpdated {
                                thread_id: thread.id.clone(),
                                state: running,
                                turn_metrics: metrics,
                            });
                        }
                    }
                    Err(err) => {
                        if self.active_turns.get(&thread.id).is_some_and(|active| {
                            active.launch_id == launch.launch_id
                                && active.connection_generation == launch.connection_generation
                        }) {
                            self.active_turns.remove(&thread.id);
                            self.clear_child_turn_activity(&thread.id);
                        }
                        self.handle_codex_dispatch_error(
                            &thread,
                            &content,
                            &images,
                            effective_model,
                            effective_thinking,
                            Some(native_tid),
                            true,
                            err,
                            now,
                        );
                    }
                }
            }
            WorkerAsyncResult::CodexTurnSteered {
                thread,
                native_tid,
                expected_turn_id,
                content,
                images,
                effective_model,
                effective_thinking,
                submitted_at,
                result,
            } => {
                // B4: Never let an in-flight `turn/steer` reply resurrect or mutate a turn
                // that has already been interrupted or cancelled via `StopTurn`.
                let turn_cancelled = self.interrupting_turns.contains_key(&thread.id)
                    || self
                        .cancelled_codex_turns
                        .get(&thread.id)
                        .is_some_and(|s| s.contains(&expected_turn_id));
                match result {
                    Ok(steered) => {
                        if turn_cancelled || !self.active_turns.contains_key(&thread.id) {
                            return;
                        }
                        self.record_child_turn_activity(&thread.id);
                        let _ = self.db.append_journal_event(
                            Some(&thread.id),
                            "codex.turn.steered",
                            &serde_json::json!({
                                "native_session_id": native_tid,
                                "expected_turn_id": expected_turn_id,
                                "turn_id": steered.turn_id,
                            })
                            .to_string(),
                            now,
                        );
                        self.update_running_action_summary(
                            &thread.id,
                            "Codex 正在处理插话指令…".to_string(),
                            now,
                        );
                    }
                    Err(err) if is_codex_steer_fallback_error(&err) => {
                        if turn_cancelled {
                            let _ = self.db.append_journal_event(
                                Some(&thread.id),
                                "codex.turn.steer_fallback_dropped_cancelled",
                                &serde_json::json!({
                                    "native_session_id": native_tid,
                                    "expected_turn_id": expected_turn_id,
                                    "reason": err.message,
                                })
                                .to_string(),
                                now,
                            );
                            return;
                        }
                        let _ = self.db.append_journal_event(
                            Some(&thread.id),
                            "codex.turn.steer_fallback",
                            &serde_json::json!({
                                "native_session_id": native_tid,
                                "expected_turn_id": expected_turn_id,
                                "reason": err.message,
                            })
                            .to_string(),
                            now,
                        );
                        if self.active_turns.contains_key(&thread.id) {
                            self.shared.enqueue_deferred_codex_prompt(
                                thread.id.clone(),
                                QueuedCodexPrompt {
                                    thread,
                                    content,
                                    images,
                                    model_id: effective_model,
                                    thinking_level: effective_thinking,
                                    submitted_at,
                                },
                            );
                        } else {
                            let fresh_thread = self
                                .db
                                .get_thread_metadata(&thread.id, now)
                                .ok()
                                .flatten()
                                .unwrap_or(thread);
                            self.dispatch_codex_prompt(
                                &fresh_thread,
                                &content,
                                images,
                                effective_model,
                                effective_thinking,
                                submitted_at,
                            );
                        }
                    }
                    Err(err) => {
                        if self.active_turns.contains_key(&thread.id)
                            && !is_transport_disconnect_error(&err)
                        {
                            self.handle_codex_steer_error(&thread, err, now);
                        } else if turn_cancelled && !is_transport_disconnect_error(&err) {
                            return;
                        } else {
                            self.handle_codex_dispatch_error(
                                &thread,
                                &content,
                                &images,
                                effective_model,
                                effective_thinking,
                                Some(native_tid),
                                true,
                                err,
                                now,
                            );
                        }
                    }
                }
            }
            WorkerAsyncResult::RemoteHostThreadsLoaded {
                host_id,
                shared_workspace_id,
                search,
                is_append,
                shared_workspaces,
                result,
            } => match result {
                Ok(resp) => {
                    let page = RemoteHostThreadsPage {
                        host_id: resp.host_id,
                        shared_workspace_id,
                        search,
                        threads: resp.threads,
                        next_cursor: resp.next_cursor,
                        has_more: resp.has_more,
                        is_append,
                        shared_workspaces,
                    };
                    self.remote_views.record_host_threads_page(page.clone());
                    self.emit(CoreEvent::RemoteHostThreadsLoaded(page));
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("LoadRemoteHostThreads({host_id})"),
                        message: err.to_string(),
                    });
                }
            },
            WorkerAsyncResult::RemoteReferenceExcerptLoaded {
                target_draft_key,
                reference,
                max_bytes,
                result,
            } => {
                let excerpt = self.finish_remote_thread_reference_excerpt(
                    target_draft_key,
                    &reference,
                    max_bytes,
                    result,
                );
                self.emit(CoreEvent::ThreadReferenceExcerptReady(excerpt));
            }
            WorkerAsyncResult::RemotePromptSent {
                host_id,
                thread_id,
                draft_key,
                draft_version,
                result,
            } => match result {
                Ok(_) => {
                    let _ = self.db.save_draft_versioned(
                        (!draft_key.is_empty()).then_some(draft_key.as_str()),
                        "",
                        draft_version as i64,
                        "[]",
                        now,
                    );
                    self.emit(CoreEvent::RemotePromptSubmitted {
                        host_id,
                        thread_id,
                        draft_key,
                        draft_version,
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("SendRemoteThreadPrompt({host_id}/{thread_id})"),
                        message: err.to_string(),
                    });
                }
            },
            WorkerAsyncResult::RemoteThreadCreated {
                host_id,
                shared_workspace_id,
                result,
            } => match result {
                Ok(resp) => {
                    self.dispatch_open_remote_thread(
                        &host_id,
                        &resp.thread_id,
                        Some(resp.shared_workspace_id),
                        DEFAULT_TRANSCRIPT_PAGE_SIZE,
                        None,
                    );
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("CreateRemoteThread({host_id}/{shared_workspace_id})"),
                        message: err.to_string(),
                    });
                }
            },
            WorkerAsyncResult::RemoteThreadStopped {
                host_id,
                thread_id,
                result,
            } => match result {
                Ok(_) => {
                    self.emit(CoreEvent::RemoteThreadStopped { host_id, thread_id });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("StopRemoteThread({host_id}/{thread_id})"),
                        message: err.to_string(),
                    });
                }
            },
            WorkerAsyncResult::RemoteCapabilitiesLoaded { host_id, result } => match result {
                Ok(resp) => {
                    self.emit(CoreEvent::RemoteCapabilitiesLoaded(resp));
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("LoadRemoteCapabilities({host_id})"),
                        message: err.to_string(),
                    });
                }
            },
            WorkerAsyncResult::RemoteThreadConfigUpdated {
                host_id,
                thread_id,
                result,
            } => match result {
                Ok(resp) => {
                    self.remote_views.update_active_config(
                        &resp.host_id,
                        &resp.thread_id,
                        resp.model_id.clone(),
                        resp.thinking_level,
                    );
                    self.emit(CoreEvent::RemoteThreadConfigUpdated {
                        host_id: resp.host_id,
                        thread_id: resp.thread_id,
                        model_id: resp.model_id,
                        thinking_level: resp.thinking_level,
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("UpdateRemoteThreadConfig({host_id}/{thread_id})"),
                        message: err.to_string(),
                    });
                }
            },
            WorkerAsyncResult::RemoteTranscriptPageLoaded {
                host_id,
                thread_id,
                is_older,
                is_newer,
                result,
            } => match result {
                Ok(page) => {
                    let reason = if is_older {
                        RemoteResyncReason::OlderHistoryPage {
                            has_more: page.has_more,
                        }
                    } else if is_newer {
                        RemoteResyncReason::NewerHistoryPage {
                            has_more: page.has_more,
                        }
                    } else {
                        RemoteResyncReason::Reconnected
                    };
                    if let Some((items, latest_seq, synced_summary, synced_pending)) = self
                        .remote_views
                        .apply_history_page(&host_id, &thread_id, page, is_older, is_newer)
                    {
                        self.peer_shared.set_remote_view_cached_items(
                            self.remote_views.cached_active_item_count(),
                        );
                        self.emit(CoreEvent::RemoteThreadResynced {
                            host_id,
                            thread_id,
                            items,
                            latest_seq,
                            thread: Some(synced_summary),
                            pending_interactions: synced_pending,
                            reason,
                        });
                    }
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("LoadRemoteTranscriptPage({host_id}/{thread_id})"),
                        message: err.to_string(),
                    });
                }
            },
            WorkerAsyncResult::RemoteWorkspaceDirLoaded {
                host_id,
                shared_workspace_id,
                result,
            } => match result {
                Ok(resp) => {
                    self.emit(CoreEvent::RemoteWorkspaceDirLoaded {
                        host_id: resp.host_id,
                        shared_workspace_id: resp.shared_workspace_id,
                        relative_path: resp.relative_path,
                        entries: resp.entries,
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("LoadRemoteWorkspaceDir({host_id}/{shared_workspace_id})"),
                        message: err.to_string(),
                    });
                }
            },
            WorkerAsyncResult::RemoteWorkspaceFileLoaded {
                host_id,
                shared_workspace_id,
                result,
            } => match result {
                Ok(resp) => {
                    self.emit(CoreEvent::RemoteWorkspaceFileLoaded {
                        host_id: resp.host_id,
                        shared_workspace_id: resp.shared_workspace_id,
                        relative_path: resp.relative_path,
                        content: resp.content,
                        total_bytes: resp.total_bytes,
                        truncated: resp.truncated,
                        is_binary: resp.is_binary,
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("ReadRemoteWorkspaceFile({host_id}/{shared_workspace_id})"),
                        message: err.to_string(),
                    });
                }
            },
            WorkerAsyncResult::RemoteThreadChangesLoaded {
                host_id,
                thread_id,
                result,
            } => match result {
                Ok(resp) => {
                    self.emit(CoreEvent::RemoteThreadChangesLoaded {
                        host_id: resp.host_id,
                        thread_id: resp.thread_id,
                        changes: resp.changes,
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("LoadRemoteThreadChanges({host_id}/{thread_id})"),
                        message: err.to_string(),
                    });
                }
            },
            WorkerAsyncResult::RemoteViewStream(signal) => {
                self.handle_remote_view_stream_signal(signal);
            }
            WorkerAsyncResult::RemoteDelegateStartFinished {
                local_delegation_id,
                target_host_id,
                caller_thread_id,
                caller_principal,
                watch_opt,
                result,
                reply_target,
            } => {
                self.finish_remote_delegate_start(
                    &local_delegation_id,
                    &target_host_id,
                    &caller_thread_id,
                    &caller_principal,
                    watch_opt,
                    result,
                    reply_target,
                    now,
                );
            }
            WorkerAsyncResult::RemoteSimpleToolFinished {
                caller_thread_id,
                caller_principal,
                host_id,
                thread_id,
                watch_registration,
                result,
                reply_target,
            } => {
                self.finish_remote_simple_tool(
                    &caller_thread_id,
                    &caller_principal,
                    &host_id,
                    thread_id.as_deref(),
                    watch_registration,
                    result,
                    reply_target,
                    now,
                );
            }
            WorkerAsyncResult::RemoteDelegationReconciled { host_id, entries } => {
                self.finish_remote_delegation_reconcile(&host_id, entries, now);
            }
            WorkerAsyncResult::PeerTransportObserved { host_id, transport } => {
                if self
                    .peer_shared
                    .set_peer_active_transport(&host_id, transport)
                {
                    self.emit(CoreEvent::PeerTransportUpdated { host_id, transport });
                }
            }
            WorkerAsyncResult::PeerRelayStateChanged(state) => {
                self.peer_shared.set_relay_state(state.clone());
                let (relay_url, connected, message) = match state {
                    RelayRegistrationState::Disabled => (None, false, "未启用".to_string()),
                    RelayRegistrationState::Connecting { relay_url } => {
                        (Some(relay_url), false, "Relay 连接中…".to_string())
                    }
                    RelayRegistrationState::Registered { relay_url } => {
                        (Some(relay_url), true, "Relay 已注册".to_string())
                    }
                    RelayRegistrationState::Error { relay_url, message } => {
                        (Some(relay_url), false, message)
                    }
                };
                self.emit(CoreEvent::PeerRelayStatusUpdated {
                    relay_url,
                    connected,
                    message,
                });
            }
            WorkerAsyncResult::LocalSessionsScanned(summary) => {
                self.emit(CoreEvent::LocalSessionsScanned(summary));
            }
            WorkerAsyncResult::LocalSessionImportItemReady {
                batch_id,
                item_result,
            } => {
                self.local_session_workers.retain(|h| !h.is_finished());
                let Some(batch) = self.active_local_imports.get_mut(&batch_id) else {
                    return;
                };
                match item_result {
                    LocalSessionPreparedItem::Duplicate => {
                        batch.outcome.skipped_duplicate_count += 1;
                    }
                    LocalSessionPreparedItem::Failed(msg) => {
                        batch.outcome.failed_count += 1;
                        batch.outcome.errors.push(msg);
                    }
                    LocalSessionPreparedItem::Ready(item, transcript_items) => {
                        match self.db.import_local_session(&item, &transcript_items, now) {
                            Ok(Some((thread, created_ws))) => {
                                batch.outcome.imported_count += 1;
                                batch.outcome.imported_threads.push(thread);
                                if let Some(ws) = created_ws {
                                    batch.outcome.created_workspaces.push(ws);
                                }
                            }
                            Ok(None) => {
                                batch.outcome.skipped_duplicate_count += 1;
                            }
                            Err(err) => {
                                batch.outcome.failed_count += 1;
                                batch.outcome.errors.push(format!(
                                    "{} ({}): 写入失败: {err}",
                                    item.title, item.external_session_id
                                ));
                            }
                        }
                    }
                }
                batch.remaining = batch.remaining.saturating_sub(1);
                if batch.remaining == 0
                    && let Some(mut finished) = self.active_local_imports.remove(&batch_id)
                {
                    finished.outcome.workspaces = self.db.list_projects(now).unwrap_or_default();
                    self.emit(CoreEvent::LocalSessionsImported(finished.outcome));
                }
            }
            WorkerAsyncResult::AgyQuotaFetched { result, force } => {
                self.agy_quota_in_flight = false;
                self.agy_quota_done_rx = None;
                if let Some(handle) = self.agy_quota_worker.take()
                    && handle.is_finished()
                {
                    let _ = handle.join();
                }
                self.agy_quota_last_fetched_at = Some(Instant::now());
                match result {
                    Ok(snapshot) => {
                        self.agy_quota_failure_count = 0;
                        self.agy_quota = Some(snapshot.clone());
                        self.emit(CoreEvent::AgyQuotaUpdated {
                            quota: Some(snapshot),
                            refreshing: false,
                            error: None,
                        });
                    }
                    Err(err) => {
                        let bump = if err.severe { 2 } else { 1 };
                        self.agy_quota_failure_count =
                            self.agy_quota_failure_count.saturating_add(bump).min(4);
                        if force {
                            self.emit(CoreEvent::AgyQuotaUpdated {
                                quota: self.agy_quota.clone(),
                                refreshing: false,
                                error: Some(err.message),
                            });
                        } else {
                            self.emit(CoreEvent::AgyQuotaUpdated {
                                quota: self.agy_quota.clone(),
                                refreshing: false,
                                error: if self.agy_quota.is_none() {
                                    Some(err.message)
                                } else {
                                    None
                                },
                            });
                        }
                    }
                }
            }
            WorkerAsyncResult::AgyUsageCollected {
                thread_id,
                generation,
                usage,
            } => {
                self.agy_usage_in_flight.remove(&thread_id);
                let latest_gen = self
                    .agy_usage_generations
                    .get(&thread_id)
                    .copied()
                    .unwrap_or(0);
                let should_apply = generation >= latest_gen && !usage.is_empty();
                if should_apply {
                    let _ = self.db.update_thread_usage_metrics(&thread_id, &usage);
                    if let Some(native_win) = usage.context_window_tokens.filter(|&w| w > 0) {
                        let updated_turn_metrics =
                            if let Some(turn) = self.active_agy_turns.get_mut(&thread_id) {
                                if turn.turn_metrics.context_window_tokens != Some(native_win) {
                                    turn.turn_metrics.context_window_tokens = Some(native_win);
                                    Some(turn.turn_metrics.clone())
                                } else {
                                    None
                                }
                            } else if let Ok(Some(mut meta)) =
                                self.db.get_thread_metadata(&thread_id, now)
                            {
                                if meta.turn_metrics.context_window_tokens != Some(native_win) {
                                    meta.turn_metrics.context_window_tokens = Some(native_win);
                                    Some(meta.turn_metrics)
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                        if let Some(metrics) = updated_turn_metrics {
                            // R-007 round-2: never touch `updated_at_ms` when persisting async
                            // context-window discovery on historical sessions.
                            let _ = self
                                .db
                                .update_thread_context_window_without_touching_recency(
                                    &thread_id,
                                    native_win,
                                );
                            self.emit(CoreEvent::TurnMetricsUpdated {
                                thread_id: thread_id.clone(),
                                turn_metrics: metrics,
                            });
                        }
                    }
                    self.emit(CoreEvent::ThreadUsageUpdated {
                        thread_id: thread_id.clone(),
                        usage,
                    });
                }
                if let Some(mut next_job) = self.agy_usage_queued.remove(&thread_id) {
                    // Refresh `previous_usage` from the latest committed SQLite snapshot before
                    // dispatching the coalesced follow-up job (R-007 round-2).
                    if let Ok(Some(committed)) = self.db.load_thread_usage_metrics(&thread_id) {
                        next_job.observation.previous_usage = Some(committed);
                    }
                    self.dispatch_agy_usage_collect_job(thread_id, next_job);
                }
            }
            WorkerAsyncResult::BiliStatusProbed {
                generation,
                discovered_binary,
                pi_plugin,
                service_status,
                codex_ca_path,
                codex_ca_missing_reason,
                checked_at,
                error,
                feedback,
            } => {
                self.handle_bili_status_probed(
                    generation,
                    discovered_binary,
                    pi_plugin,
                    service_status,
                    codex_ca_path,
                    codex_ca_missing_reason,
                    checked_at,
                    error,
                    feedback,
                );
            }
            WorkerAsyncResult::BiliSessionOffloadFetched { thread_id, result } => {
                self.handle_bili_session_offload_fetched(thread_id, result);
            }
            WorkerAsyncResult::BiliPiPluginInstalled { result, pi_plugin } => {
                self.handle_bili_pi_plugin_installed(result, pi_plugin);
            }
            WorkerAsyncResult::BiliEndpointTested { feedback } => {
                self.prune_finished_bili_workers();
                self.emit(CoreEvent::BiliActionFeedback(feedback));
            }
            WorkerAsyncResult::BtwExplainDelta {
                request_id,
                thread_id,
                delta,
            } => {
                self.handle_btw_async_delta(request_id, thread_id, delta);
            }
            WorkerAsyncResult::BtwExplainFinished {
                request_id,
                thread_id,
                ok,
                error,
            } => {
                self.handle_btw_async_finished(request_id, thread_id, ok, error);
            }
        }
    }

    pub(super) fn shutdown_local_session_workers(&mut self) {
        self.local_session_cancel.store(true, Ordering::Release);
        self.active_local_imports.clear();
        for handle in std::mem::take(&mut self.local_session_workers) {
            let _ = handle.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_worker_loop(
    source: DbSource,
    cmd_rx: Receiver<UiCommand>,
    control_rx: Receiver<ControlCall>,
    peer_control_client: ControlClient,
    subscriptions: EventSubscriptionRegistry<SequencedEvent>,
    shared: Arc<SharedChannelState>,
    codex_factory: Option<CodexClientFactory>,
    pi_factory: Option<PiClientFactory>,
    agy_factory: Option<AgyClientFactory>,
    pi_idle_reclaim_timeout: Option<Duration>,
    agy_idle_reclaim_timeout: Option<Duration>,
    watchdog: Watchdog,
    agy_native_home: Option<PathBuf>,
    codex_mode: CoreCodexMode,
    pi_mode: CorePiMode,
    agy_quota_mode: CoreAgyMode,
    agy_native_reader: Arc<dyn AgyNativeStateReader>,
    agy_wake_poll_interval: Duration,
    agy_wake_expect_timeout: Duration,
    control_pipe_name: Option<String>,
    session_credentials: SessionCredentialRegistry,
    peer_identity_dir: Option<PathBuf>,
    peer_listen_addr: Option<SocketAddr>,
    allow_loopback_peer_for_test: bool,
    peer_relay_url_override: Option<String>,
    peer_relay_tls: RelayTlsConfig,
    peer_disable_direct_for_test: bool,
    peer_shared: Arc<PeerRuntimeShared>,
    bili_config: Option<BiliConfig>,
    bili_injector: BiliLaunchInjector,
) {
    let seq_gen = SeqGenerator::new();
    let effective_identity_dir = peer_identity_dir.or_else(|| match source {
        DbSource::File(ref path) => path.parent().map(|p| p.join("peer_identity")),
        DbSource::InMemory => None,
    });
    let host_identity = match effective_identity_dir {
        Some(ref dir) => HostIdentity::load_or_generate(dir).or_else(|_| HostIdentity::generate_ephemeral()),
        None => HostIdentity::generate_ephemeral(),
    }
    .expect("failed to initialize local Ed25519 host identity");
    peer_shared.set_host_identity(host_identity.clone());

    let db_res = match source {
        DbSource::File(ref path) => WorkbenchDb::open(path),
        DbSource::InMemory => WorkbenchDb::open_in_memory(),
    };
    let mut db = match db_res {
        Ok(db) => db,
        Err(err) => {
            emit_event(
                &seq_gen,
                &subscriptions,
                &shared,
                CoreEvent::Error {
                    operation: "OpenDatabase".into(),
                    message: err.to_string(),
                },
            );
            return;
        }
    };

    // M4-02 crash/restart reconciliation: any delegation stuck in `Dispatching` without
    // persisted native acceptance evidence is atomically marked `UnknownDispatch` and NEVER auto-retried.
    let boot_now = unix_epoch_ms();
    let _ = reconcile_in_flight_delegations(
        &mut db,
        "核心运行时重启，派发中委派缺少原生受理证据，已标为 UnknownDispatch（未自动重跑）",
        boot_now,
    );
    // M5-03 crash/restart watch reconciliation: Delivering -> Undeliverable, already-terminal Armed -> PendingDelivery,
    // interrupted running Armed -> Cancelled(Interrupted), expired Armed -> TimedOut.
    let startup_watch_reconcile = reconcile_watches_on_startup(&mut db, boot_now).ok();
    // Watches need the pre-crash Running state to identify interrupted targets.
    if startup_watch_reconcile.is_some()
        && let Err(err) = db.reconcile_stale_running_threads_on_startup(boot_now)
    {
        emit_event(
            &seq_gen,
            &subscriptions,
            &shared,
            CoreEvent::Error {
                operation: "ReconcileStaleRunningThreads".into(),
                message: err.to_string(),
            },
        );
    }

    let peer_trust_store = peer_shared.trust_store().clone();
    let _ = peer_trust_store.sync_from_db(&db);
    let peer_net = Arc::new(PeerNetworkRuntime::new());
    let initial_peer_relay_url = if let Some(override_url) = peer_relay_url_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        db.set_peer_relay_url(Some(override_url), boot_now)
            .ok()
            .flatten()
    } else {
        db.get_peer_relay_url().ok().flatten()
    };

    let (async_result_tx, async_result_rx) = flume::bounded::<WorkerAsyncResult>(128);

    let initial_bili_config = bili_config.unwrap_or_default().normalized();
    bili_injector.update(crate::harness::bili::BiliLaunchContext {
        config: initial_bili_config.clone(),
        service_status: BiliServiceStatus::Stopped,
        pi_plugin_installed: false,
        codex_combined_ca_path: None,
    });

    let mut worker = CoreWorker {
        db,
        seq_gen,
        subscriptions,
        shared,
        async_result_tx,
        async_result_rx: Some(async_result_rx),
        pending_turn_launches: PendingTurnLaunchGuard::new(),
        codex_dispatch_workers: Vec::new(),
        codex_factory,
        codex_client: None,
        codex_catalog: Vec::new(),
        pi_factory,
        agy_factory,
        agy_native_home,
        codex_mode,
        pi_mode,
        agy_quota_mode,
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
        agy_native_reader,
        agy_idle_reclaim_timeout,
        agy_wake_poll_interval,
        agy_wake_expect_timeout,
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
        pi_idle_reclaim_timeout,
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
        control_pipe_name,
        session_credentials,
        active_delegations_by_child: HashMap::new(),
        in_flight_watch_wakes: HashMap::new(),
        watchdog,
        child_turn_last_activity_at: HashMap::new(),
        host_identity,
        pairing_nonces: PairingNonceRegistry::new(),
        peer_trust_store,
        peer_shared,
        peer_net,
        peer_control_client,
        remote_views: RemoteHostViewManager::new(),
        active_remote_stream: None,
        remote_stream_gen: 0,
        remote_watch_subscribers: HashMap::new(),
        peer_relay_url: initial_peer_relay_url,
        peer_relay_tls,
        peer_disable_direct_for_test,
        next_local_import_batch_id: 0,
        active_local_imports: HashMap::new(),
        local_session_cancel: Arc::new(AtomicBool::new(false)),
        local_session_workers: Vec::new(),
        bili_config: initial_bili_config,
        bili_manager: BiliManager::new(),
        bili_injector,
        bili_service_status: BiliServiceStatus::Stopped,
        bili_discovered_binary: None,
        bili_pi_plugin: BiliPiPluginStatus::default(),
        bili_codex_ca_path: None,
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

    if let Some(listen_addr) = peer_listen_addr {
        match worker.start_peer_server(listen_addr, allow_loopback_peer_for_test) {
            Ok(bound) => {
                worker.emit(CoreEvent::PeerServerStarted {
                    host_id: worker.host_identity.host_id().to_string(),
                    listen_addr: bound.to_string(),
                });
            }
            Err(err) => {
                worker.emit(CoreEvent::Error {
                    operation: "StartPeerServer".into(),
                    message: err.to_string(),
                });
            }
        }
    }

    if worker.peer_relay_url.is_some()
        && let Err(err) = worker.start_or_update_relay_registration()
    {
        worker.emit(CoreEvent::Error {
            operation: "StartPeerRelay".into(),
            message: err.to_string(),
        });
    }

    if let Some(reconcile) = startup_watch_reconcile {
        let drain_now = unix_epoch_ms();
        for parent_tid in reconcile.pending_notify_thread_ids {
            worker.drain_pending_watches_for_parent(&parent_tid, drain_now);
        }
    }

    loop {
        let has_watches = has_active_or_pending_watches(&worker.db);
        let has_stall_monitoring = worker.watchdog.timeout.is_some()
            && !worker.child_turn_last_activity_at.is_empty();
        let input = if worker.reclaim_done_rx.is_none()
            && worker.codex_client.is_none()
            && worker.pi_clients.is_empty()
            && worker.agy_clients.is_empty()
            && worker.pi_reclaim_done_rxs.is_empty()
            && worker.agy_reclaim_done_rxs.is_empty()
            && worker.pending_turn_launches.is_empty()
            && !has_watches
            && !has_stall_monitoring
        {
            // Zero-polling idle wait when no Harness process has been lazily started.
            let mut selector = Selector::new()
                .recv(&cmd_rx, WorkerInput::Command)
                .recv(&control_rx, WorkerInput::Control);
            if let Some(ref async_rx) = worker.async_result_rx {
                selector = selector.recv(async_rx, |res| WorkerInput::Async(Box::new(res)));
            }
            Some(selector.wait())
        } else {
            let codex_rx = worker
                .codex_client
                .as_ref()
                .map(CodexClient::clone_event_receiver);
            let pi_rxs: Vec<(String, Receiver<PiEvent>)> = worker
                .pi_clients
                .iter()
                .map(|(tid, client)| (tid.clone(), client.event_receiver().clone()))
                .collect();
            let agy_rxs: Vec<(String, Receiver<AgyEvent>)> = worker
                .agy_clients
                .iter()
                .map(|(tid, client)| (tid.clone(), client.event_receiver().clone()))
                .collect();
            let pi_reclaim_rxs: Vec<(String, Receiver<PiReclaimTeardownOutcome>)> = worker
                .pi_reclaim_done_rxs
                .iter()
                .map(|(tid, rx)| (tid.clone(), rx.clone()))
                .collect();
            let agy_reclaim_rxs: Vec<(String, Receiver<AgyReclaimTeardownOutcome>)> = worker
                .agy_reclaim_done_rxs
                .iter()
                .map(|(tid, rx)| (tid.clone(), rx.clone()))
                .collect();
            let mut timeout = if worker.reclaim_done_rx.is_some()
                || !worker.pi_reclaim_done_rxs.is_empty()
                || !worker.agy_reclaim_done_rxs.is_empty()
            {
                Duration::from_millis(50)
            } else {
                Duration::from_millis(200)
            };
            if !worker.pi_clients.is_empty()
                && let Some(idle_limit) = worker.pi_idle_reclaim_timeout
            {
                let half = idle_limit / 2;
                let adaptive = half.clamp(Duration::from_millis(20), Duration::from_millis(200));
                timeout = timeout.min(adaptive);
            }
            if !worker.agy_clients.is_empty() {
                if let Some(idle_limit) = worker.agy_idle_reclaim_timeout {
                    let half = idle_limit / 2;
                    let adaptive =
                        half.clamp(Duration::from_millis(20), Duration::from_millis(200));
                    timeout = timeout.min(adaptive);
                }
                let has_agy_watch = worker
                    .agy_background_trackers
                    .values()
                    .any(AgyBackgroundTracker::has_active_work)
                    || worker
                        .agy_wake_observers
                        .values()
                        .any(|obs| obs.is_observing() || obs.last_native_status() == AgyNativeStatus::Running)
                    || has_watches;
                if has_agy_watch {
                    let adaptive = worker
                        .agy_wake_poll_interval
                        .clamp(Duration::from_millis(20), Duration::from_millis(200));
                    timeout = timeout.min(adaptive);
                }
            }
            if has_watches {
                timeout = timeout.min(Duration::from_millis(100));
            }
            if has_stall_monitoring
                && let Some(stall_limit) = worker.watchdog.timeout
            {
                let half = stall_limit.min(worker.watchdog.window) / 2;
                let adaptive = half.clamp(Duration::from_millis(20), Duration::from_millis(200));
                timeout = timeout.min(adaptive);
            }

            let mut selector = Selector::new()
                .recv(&cmd_rx, WorkerInput::Command)
                .recv(&control_rx, WorkerInput::Control);
            if let Some(ref async_rx) = worker.async_result_rx {
                selector = selector.recv(async_rx, |res| WorkerInput::Async(Box::new(res)));
            }
            if let Some(ref reclaim_rx) = worker.reclaim_done_rx {
                selector = selector.recv(reclaim_rx, WorkerInput::ReclaimDone);
            }
            if let Some(ref rx) = codex_rx {
                selector = selector.recv(rx, WorkerInput::Codex);
            }
            for (tid, rx) in &pi_rxs {
                let tid_owned = tid.clone();
                selector = selector.recv(rx, move |res| WorkerInput::Pi {
                    thread_id: tid_owned.clone(),
                    event: res,
                });
            }
            for (tid, rx) in &agy_rxs {
                let tid_owned = tid.clone();
                selector = selector.recv(rx, move |res| WorkerInput::Agy {
                    thread_id: tid_owned.clone(),
                    event: res,
                });
            }
            for (tid, rx) in &pi_reclaim_rxs {
                let tid_owned = tid.clone();
                selector = selector.recv(rx, move |res| WorkerInput::PiReclaimDone {
                    thread_id: tid_owned.clone(),
                    outcome: res,
                });
            }
            for (tid, rx) in &agy_reclaim_rxs {
                let tid_owned = tid.clone();
                selector = selector.recv(rx, move |res| WorkerInput::AgyReclaimDone {
                    thread_id: tid_owned.clone(),
                    outcome: res,
                });
            }
            selector.wait_timeout(timeout).ok()
        };

        match input {
            Some(WorkerInput::Command(Ok(UiCommand::Shutdown)))
            | Some(WorkerInput::Command(Err(_))) => {
                worker
                    .shared
                    .shutdown_requested
                    .store(true, Ordering::Release);
                worker.flush_drafts();
                worker.close_active_remote_thread_view();
                worker.stop_relay_registration();
                worker.stop_peer_server();
                drop(worker.async_result_rx.take());
                worker.shutdown_btw_tasks();
                worker.shutdown_local_session_workers();
                worker.shutdown_bili();
                worker.shutdown_codex();
                worker.shutdown_all_pi();
                worker.shutdown_all_agy();
                worker.emit(CoreEvent::ShutdownComplete);
                break;
            }
            Some(WorkerInput::Command(Ok(cmd))) => {
                worker.handle_command(cmd);
                worker.flush_drafts();
            }
            Some(WorkerInput::Control(Ok(call))) => {
                worker.handle_control_call(call);
            }
            Some(WorkerInput::Control(Err(_))) => {}
            Some(WorkerInput::Async(res)) => {
                if let Ok(async_res) = *res {
                    worker.handle_worker_async_result(async_res, unix_epoch_ms());
                }
            }
            Some(WorkerInput::Codex(Ok(ev))) => {
                if !worker.handle_watchdog_codex_event(&ev) {
                    worker.handle_codex_event(ev);
                }
            }
            Some(WorkerInput::Codex(Err(_))) => {
                worker.handle_codex_disconnect(
                    "Codex 事件通道意外断开".to_string(),
                    Vec::new(),
                    unix_epoch_ms(),
                );
            }
            Some(WorkerInput::Pi {
                thread_id,
                event: Ok(ev),
            }) => {
                worker.handle_pi_event(thread_id, ev);
            }
            Some(WorkerInput::Pi {
                thread_id,
                event: Err(_),
            }) => {
                worker.handle_pi_disconnect(
                    thread_id,
                    "Pi 事件通道意外断开".to_string(),
                    Vec::new(),
                    unix_epoch_ms(),
                );
            }
            Some(WorkerInput::Agy {
                thread_id,
                event: Ok(ev),
            }) => {
                worker.handle_agy_event(thread_id, ev);
            }
            Some(WorkerInput::Agy {
                thread_id,
                event: Err(_),
            }) => {
                worker.handle_agy_disconnect(
                    thread_id,
                    "agy 事件通道意外断开".to_string(),
                    Vec::new(),
                    unix_epoch_ms(),
                );
            }
            Some(WorkerInput::ReclaimDone(Ok(outcome))) => {
                worker.handle_reclaim_completed(outcome, unix_epoch_ms());
            }
            Some(WorkerInput::ReclaimDone(Err(_))) => {
                worker.handle_reclaim_completed(
                    ReclaimTeardownOutcome {
                        ok: false,
                        remaining_pids: Vec::new(),
                        error: Some("回收后台线程异常退出".to_string()),
                        elapsed_ms: 0,
                    },
                    unix_epoch_ms(),
                );
            }
            Some(WorkerInput::PiReclaimDone {
                outcome: Ok(outcome),
                ..
            }) => {
                worker.handle_pi_reclaim_completed(outcome, unix_epoch_ms());
            }
            Some(WorkerInput::PiReclaimDone {
                thread_id,
                outcome: Err(_),
            }) => {
                worker.handle_pi_reclaim_completed(
                    PiReclaimTeardownOutcome {
                        thread_id,
                        ok: false,
                        remaining_pids: Vec::new(),
                        error: Some("Pi 回收后台线程异常退出".to_string()),
                        elapsed_ms: 0,
                        auto_triggered: false,
                    },
                    unix_epoch_ms(),
                );
            }
            Some(WorkerInput::AgyReclaimDone {
                outcome: Ok(outcome),
                ..
            }) => {
                worker.handle_agy_reclaim_completed(outcome, unix_epoch_ms());
            }
            Some(WorkerInput::AgyReclaimDone {
                thread_id,
                outcome: Err(_),
            }) => {
                worker.handle_agy_reclaim_completed(
                    AgyReclaimTeardownOutcome {
                        thread_id,
                        ok: false,
                        remaining_pids: Vec::new(),
                        error: Some("agy 回收后台线程异常退出".to_string()),
                        elapsed_ms: 0,
                        auto_triggered: false,
                    },
                    unix_epoch_ms(),
                );
            }
            None => {}
        }

        worker.tick_timers();

        if worker.shared.shutdown_requested.load(Ordering::Acquire) && cmd_rx.is_empty() {
            worker.flush_drafts();
            worker.close_active_remote_thread_view();
            worker.stop_relay_registration();
            worker.stop_peer_server();
            drop(worker.async_result_rx.take());
            worker.shutdown_btw_tasks();
            worker.shutdown_local_session_workers();
            worker.shutdown_bili();
            worker.shutdown_codex();
            worker.shutdown_all_pi();
            worker.shutdown_all_agy();
            worker.emit(CoreEvent::ShutdownComplete);
            break;
        }
    }
}
