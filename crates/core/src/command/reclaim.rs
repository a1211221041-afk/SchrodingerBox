//! Shared/per-thread process reclaim gates, teardown execution, and reclaim reporting.

use super::*;

impl CoreWorker {
    pub(super) fn emit_reclaim_report(
        &self,
        phase: ReclaimPhase,
        blockers: Vec<crate::lifecycle::ReclaimBlocker>,
        message: String,
    ) {
        let (alive_child_processes, final_message) = match self.current_codex_alive_child_count() {
            Ok(count) => (count, message),
            Err(err) => {
                let fallback = usize::from(
                    self.codex_client
                        .as_ref()
                        .and_then(CodexClient::root_pid)
                        .is_some(),
                );
                (
                    fallback,
                    format!("{message}（查询 Job Object 失败：{}）", err.message),
                )
            }
        };
        self.emit(CoreEvent::ProcessReclaimUpdated(ProcessReclaimReport {
            harness: HarnessKind::Codex,
            thread_id: None,
            phase,
            process_running: self.codex_client.is_some() || self.codex_lifecycle.is_reclaiming(),
            alive_child_processes,
            blockers,
            message: final_message,
            last_resume_latency_ms: self.last_resume_latency_ms,
            last_resumed_session_id: self.last_resumed_session_id.clone(),
            queued_prompts: self.codex_lifecycle.queued_prompt_count(),
            auto_triggered: false,
        }));
    }

    pub(super) fn emit_pi_reclaim_report(
        &self,
        thread_id: Option<&str>,
        phase: ReclaimPhase,
        blockers: Vec<crate::lifecycle::ReclaimBlocker>,
        message: String,
        auto_triggered: bool,
    ) {
        let (alive_child_processes, final_message) = match self.current_pi_alive_child_count() {
            Ok(count) => (count, message),
            Err(err) => {
                let fallback = self
                    .pi_clients
                    .values()
                    .filter(|c| c.root_pid().is_some())
                    .count();
                (
                    fallback,
                    format!("{message}（查询 Pi Job Object 失败：{}）", err.message),
                )
            }
        };
        let any_reclaiming = self
            .pi_lifecycles
            .values()
            .any(ProcessLifecycleQueue::is_reclaiming);
        self.emit(CoreEvent::ProcessReclaimUpdated(ProcessReclaimReport {
            harness: HarnessKind::Pi,
            thread_id: thread_id.map(str::to_string),
            phase,
            process_running: !self.pi_clients.is_empty() || any_reclaiming,
            alive_child_processes,
            blockers,
            message: final_message,
            last_resume_latency_ms: self.last_pi_resume_latency_ms,
            last_resumed_session_id: self.last_pi_resumed_session_id.clone(),
            queued_prompts: self.total_pi_queued_prompts(),
            auto_triggered,
        }));
    }

    pub(super) fn emit_agy_reclaim_report(
        &self,
        thread_id: Option<&str>,
        phase: ReclaimPhase,
        blockers: Vec<crate::lifecycle::ReclaimBlocker>,
        message: String,
        auto_triggered: bool,
    ) {
        let (alive_child_processes, final_message) = match self.current_agy_alive_child_count() {
            Ok(count) => (count, message),
            Err(err) => {
                let fallback = self
                    .agy_clients
                    .values()
                    .filter(|c| c.root_pid().is_some())
                    .count();
                (
                    fallback,
                    format!("{message}（查询 agy Job Object 失败：{}）", err.message),
                )
            }
        };
        let any_reclaiming = self
            .agy_lifecycles
            .values()
            .any(ProcessLifecycleQueue::is_reclaiming);
        self.emit(CoreEvent::ProcessReclaimUpdated(ProcessReclaimReport {
            harness: HarnessKind::Agy,
            thread_id: thread_id.map(str::to_string),
            phase,
            process_running: !self.agy_clients.is_empty() || any_reclaiming,
            alive_child_processes,
            blockers,
            message: final_message,
            last_resume_latency_ms: self.last_agy_resume_latency_ms,
            last_resumed_session_id: self.last_agy_resumed_session_id.clone(),
            queued_prompts: self.total_agy_queued_prompts(),
            auto_triggered,
        }));
    }

    /// Counts active child delegations and `armed`/`pending_delivery` watches waiting to notify
    /// `local_tid`, returning `(count, detail)` so idle-reclaim never kills a parent session while
    /// delegated child sessions are still running or waiting to deliver results.
    fn active_delegation_or_watch_blocker_for_thread(
        &self,
        local_tid: &str,
    ) -> (usize, Option<String>) {
        let active_watches =
            crate::watch::count_active_watches_for_notify_thread(&self.db, local_tid);
        let active_delegations =
            crate::delegation::count_active_delegations_for_parent(&self.db, local_tid);
        let total = active_watches.saturating_add(active_delegations);
        if total == 0 {
            return (0, None);
        }
        let detail = match (active_delegations, active_watches) {
            (d, w) if d > 0 && w > 0 => {
                format!("存在 {d} 个运行中子会话委派与 {w} 个活跃子会话监听")
            }
            (d, 0) => format!("存在 {d} 个运行中子会话委派"),
            (0, w) => format!("存在 {w} 个活跃子会话监听"),
            _ => unreachable!(),
        };
        (total, Some(detail))
    }

    pub(super) fn collect_codex_reclaim_snapshots(&self, now: i64) -> Vec<SessionReclaimSnapshot> {
        let mut thread_ids: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut push_tid = |tid: &str| {
            if !tid.is_empty() && seen.insert(tid.to_string()) {
                thread_ids.push(tid.to_string());
            }
        };

        for tid in &self.codex_hosted_threads {
            push_tid(tid);
        }
        for tid in self.active_turns.keys() {
            push_tid(tid);
        }
        for tid in self.pending_turn_launches.pending_thread_ids() {
            push_tid(&tid);
        }
        for tid in &self.compacting_threads {
            push_tid(tid);
        }
        for tid in self.interrupting_turns.keys() {
            push_tid(tid);
        }
        for pending in self.pending_server_requests.values() {
            push_tid(&pending.local_thread_id);
        }
        for tid in self.active_background_tasks.keys() {
            push_tid(tid);
        }
        if let Ok(db_active) = self
            .db
            .list_active_or_pending_thread_ids_for_harness(HarnessKind::Codex)
        {
            for tid in db_active {
                push_tid(&tid);
            }
        }
        thread_ids.sort();

        let mut snapshots = Vec::with_capacity(thread_ids.len());
        let mut mapped_server_reqs = 0usize;

        for tid in thread_ids {
            let meta = self.db.get_thread_metadata(&tid, now).ok().flatten();
            let (title, native_session_id, db_running, pending_interactions) = match meta {
                Some(m) => (
                    m.title,
                    m.native_session_id,
                    m.state.is_running(),
                    m.pending_interactions.len(),
                ),
                None => (tid.clone(), None, false, 0),
            };
            let resume_credential_persisted = native_session_id
                .as_deref()
                .is_some_and(|id| !id.trim().is_empty());
            let pending_srv = self
                .pending_server_requests
                .values()
                .filter(|p| p.local_thread_id == tid)
                .count();
            mapped_server_reqs = mapped_server_reqs.saturating_add(pending_srv);
            let (delegation_bg, delegation_detail) =
                self.active_delegation_or_watch_blocker_for_thread(&tid);
            let bg_count = self
                .active_background_tasks
                .get(&tid)
                .map_or(0, HashSet::len)
                .saturating_add(delegation_bg);
            let queued_messages = self
                .codex_lifecycle
                .queued_prompt_count_matching(|p| p.thread.id == tid);

            snapshots.push(SessionReclaimSnapshot {
                thread_id: tid.clone(),
                thread_title: title,
                native_session_id,
                resume_credential_persisted,
                has_active_turn: self.active_turns.contains_key(&tid)
                    || self.pending_turn_launches.has_pending(&tid)
                    || db_running,
                is_compacting: self.compacting_threads.contains(&tid),
                is_interrupting: self.interrupting_turns.contains_key(&tid),
                pending_interactions,
                pending_server_requests: pending_srv,
                background_tasks: BackgroundTasksState::Known(bg_count),
                background_detail: delegation_detail,
                queued_messages,
                pending_steers: 0,
            });
        }

        // Safety net: catch any unanswered server request registered on the transport that
        // was not yet mapped to a local thread ID.
        if let Some(ref client) = self.codex_client {
            let transport_pending = client.pending_server_request_count();
            if transport_pending > mapped_server_reqs {
                snapshots.push(SessionReclaimSnapshot {
                    thread_id: "codex-transport".to_string(),
                    thread_title: "Codex 共享进程".to_string(),
                    native_session_id: Some("transport".to_string()),
                    resume_credential_persisted: true,
                    has_active_turn: false,
                    is_compacting: false,
                    is_interrupting: false,
                    pending_interactions: 0,
                    pending_server_requests: transport_pending - mapped_server_reqs,
                    background_tasks: BackgroundTasksState::Known(0),
                    background_detail: None,
                    queued_messages: 0,
                    pending_steers: 0,
                });
            }
        }

        snapshots
    }

    pub(super) fn collect_pi_reclaim_snapshot(&self, local_tid: &str, now: i64) -> SessionReclaimSnapshot {
        let meta = self.db.get_thread_metadata(local_tid, now).ok().flatten();
        let (title, native_session_id, db_running, db_pending_interactions) = match meta {
            Some(m) => (
                m.title,
                m.native_session_id,
                m.state.is_running(),
                m.pending_interactions.len(),
            ),
            None => (local_tid.to_string(), None, false, 0),
        };
        let session_file = self
            .db
            .get_thread_native_session_file(local_tid)
            .ok()
            .flatten();
        let resume_credential_persisted = native_session_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty())
            && session_file
                .as_deref()
                .is_some_and(|sf| PathBuf::from(sf).is_file());
        let pending_pi_local = self
            .pending_pi_interactions
            .values()
            .filter(|p| p.local_thread_id == local_tid)
            .count();
        let transport_pending = self
            .pi_clients
            .get(local_tid)
            .map_or(0, PiClient::pending_interaction_count);
        let queued_messages = self
            .pi_lifecycles
            .get(local_tid)
            .map_or(0, ProcessLifecycleQueue::queued_prompt_count);
        let is_interrupting = self
            .pi_aborted_turn_tokens
            .get(local_tid)
            .is_some_and(|q| !q.is_empty());

        let (delegation_bg, delegation_detail) =
            self.active_delegation_or_watch_blocker_for_thread(local_tid);
        SessionReclaimSnapshot {
            thread_id: local_tid.to_string(),
            thread_title: title,
            native_session_id,
            resume_credential_persisted,
            has_active_turn: self.active_pi_turns.contains_key(local_tid) || db_running,
            is_compacting: self.pi_compacting_threads.contains(local_tid),
            is_interrupting,
            pending_interactions: db_pending_interactions.max(pending_pi_local),
            pending_server_requests: transport_pending.max(pending_pi_local),
            background_tasks: BackgroundTasksState::Known(delegation_bg),
            background_detail: delegation_detail,
            queued_messages,
            pending_steers: 0,
        }
    }

    /// Evaluates the 5 reclaim gates for one Pi session and starts background Job Object
    /// teardown if allowed. Returns `Ok(true)` if teardown began, `Ok(false)` if already stopped/
    /// reclaiming, or `Err(blockers)` if blocked by safety gates.
    pub(super) fn try_reclaim_pi_thread(
        &mut self,
        local_tid: &str,
        auto_triggered: bool,
        now: i64,
    ) -> Result<bool, Vec<crate::lifecycle::ReclaimBlocker>> {
        if self
            .pi_lifecycles
            .get(local_tid)
            .is_some_and(ProcessLifecycleQueue::is_reclaiming)
        {
            if !auto_triggered {
                self.emit_pi_reclaim_report(
                    Some(local_tid),
                    ReclaimPhase::Reclaiming,
                    Vec::new(),
                    "Pi 空闲回收正在进行中，等待旧进程树归零…".to_string(),
                    false,
                );
            }
            return Ok(false);
        }

        if !self.pi_clients.contains_key(local_tid) {
            if let Some(lifecycle) = self.pi_lifecycles.get_mut(local_tid) {
                lifecycle.mark_stopped();
            }
            return Ok(false);
        }

        let snapshot = self.collect_pi_reclaim_snapshot(local_tid, now);
        match evaluate_shared_process_reclaim(&[snapshot]) {
            ReclaimDecision::Blocked(blockers) => {
                let summary = format_reclaim_blockers_summary(&blockers);
                let _ = self.db.append_journal_event(
                    Some(local_tid),
                    "pi.reclaim.blocked",
                    &serde_json::json!({
                        "auto_triggered": auto_triggered,
                        "blocker_count": blockers.len(),
                        "summary": summary,
                    })
                    .to_string(),
                    now,
                );
                if auto_triggered {
                    let kinds: Vec<ReclaimBlockerKind> =
                        blockers.iter().map(|b| b.kind).collect();
                    self.pi_auto_reclaim_blocked_kinds
                        .insert(local_tid.to_string(), kinds);
                }
                self.emit_pi_reclaim_report(
                    Some(local_tid),
                    ReclaimPhase::Blocked,
                    blockers.clone(),
                    if auto_triggered {
                        format!("自动空闲回收被{summary}")
                    } else {
                        summary
                    },
                    auto_triggered,
                );
                Err(blockers)
            }
            ReclaimDecision::Allowed => {
                let lifecycle = self.pi_lifecycles.entry(local_tid.to_string()).or_default();
                lifecycle.mark_active();
                if lifecycle.begin_reclaim() != ReclaimTransition::BeginReclaim {
                    return Ok(false);
                }
                let Some(mut client) = self.pi_clients.remove(local_tid) else {
                    if let Some(q) = self.pi_lifecycles.get_mut(local_tid) {
                        q.finish_reclaim();
                    }
                    return Ok(false);
                };
                self.clear_pi_bili_spawn_fingerprint(local_tid);
                self.session_credentials
                    .revoke_for_thread(local_tid, Some(HarnessKind::Pi));
                let job = client.job();
                self.pi_last_activity_at.remove(local_tid);
                self.pi_auto_reclaim_blocked_kinds.remove(local_tid);
                self.pi_compacting_threads.remove(local_tid);
                self.pi_aborted_turn_tokens.remove(local_tid);

                self.emit_pi_reclaim_report(
                    Some(local_tid),
                    ReclaimPhase::Reclaiming,
                    Vec::new(),
                    if auto_triggered {
                        "空闲达阈值且门禁通过，正在自动停止 Pi 并核对 Job 子进程归零…".to_string()
                    } else {
                        "门禁通过，正在停止 Pi 会话并核对 Job 子进程归零…".to_string()
                    },
                    auto_triggered,
                );

                let (tx, rx) = flume::bounded(1);
                let tid_owned = local_tid.to_string();
                let worker = thread::Builder::new()
                    .name("pi-reclaim-teardown".to_string())
                    .spawn(move || {
                        let started = Instant::now();
                        let shutdown_res = client.shutdown(Duration::from_secs(3));
                        let alive_pids_res = job.as_ref().map(|j| j.alive_pids());
                        let (ok, remaining_pids, error) =
                            evaluate_reclaim_teardown_result(shutdown_res, alive_pids_res);
                        let _ = tx.send(PiReclaimTeardownOutcome {
                            thread_id: tid_owned,
                            ok,
                            remaining_pids,
                            error,
                            elapsed_ms: started.elapsed().as_millis() as u64,
                            auto_triggered,
                        });
                    })
                    .expect("failed to spawn pi-reclaim-teardown thread");
                self.pi_reclaim_done_rxs
                    .insert(local_tid.to_string(), rx);
                self.pi_reclaim_workers
                    .insert(local_tid.to_string(), worker);
                Ok(true)
            }
        }
    }

    pub(super) fn handle_pi_reclaim_idle_process(&mut self, now: i64) {
        let mut active_tids: Vec<String> = self.pi_clients.keys().cloned().collect();
        active_tids.sort();
        let any_reclaiming = self
            .pi_lifecycles
            .values()
            .any(ProcessLifecycleQueue::is_reclaiming);

        if active_tids.is_empty() {
            if any_reclaiming {
                self.emit_pi_reclaim_report(
                    None,
                    ReclaimPhase::Reclaiming,
                    Vec::new(),
                    "Pi 空闲回收正在进行中，等待旧进程树归零…".to_string(),
                    false,
                );
            } else {
                self.sample_and_emit_memory();
                self.emit_pi_reclaim_report(
                    None,
                    ReclaimPhase::Idle,
                    Vec::new(),
                    "当前无活跃 Pi 进程，无需回收".to_string(),
                    false,
                );
            }
            return;
        }

        for tid in active_tids {
            let _ = self.try_reclaim_pi_thread(&tid, false, now);
        }
    }

    pub(super) fn handle_pi_reclaim_completed(&mut self, outcome: PiReclaimTeardownOutcome, now: i64) {
        let tid = outcome.thread_id.clone();
        self.pi_reclaim_done_rxs.remove(&tid);
        if let Some(handle) = self.pi_reclaim_workers.remove(&tid) {
            let _ = handle.join();
        }
        let queued = self
            .pi_lifecycles
            .entry(tid.clone())
            .or_default()
            .finish_reclaim();
        self.sample_and_emit_memory();

        let _ = self.db.append_journal_event(
            Some(&tid),
            "pi.reclaim.completed",
            &serde_json::json!({
                "ok": outcome.ok,
                "remaining_pids": outcome.remaining_pids,
                "elapsed_ms": outcome.elapsed_ms,
                "queued_prompts": queued.len(),
                "auto_triggered": outcome.auto_triggered,
            })
            .to_string(),
            now,
        );

        let alive_now = self.current_pi_alive_child_count().unwrap_or(0);
        let any_reclaiming = self
            .pi_lifecycles
            .values()
            .any(ProcessLifecycleQueue::is_reclaiming);

        if outcome.ok {
            let msg = if queued.is_empty() {
                if outcome.auto_triggered {
                    format!(
                        "已自动回收 Pi 空闲进程，Job 存活子进程 0（耗时 {} ms）",
                        outcome.elapsed_ms
                    )
                } else {
                    format!(
                        "已回收 Pi 空闲进程，Job 存活子进程 0（耗时 {} ms）",
                        outcome.elapsed_ms
                    )
                }
            } else {
                format!(
                    "旧 Pi 进程已归零，正在冷续原会话并发送 {} 条暂存消息…",
                    queued.len()
                )
            };
            self.emit(CoreEvent::ProcessReclaimUpdated(ProcessReclaimReport {
                harness: HarnessKind::Pi,
                thread_id: Some(tid.clone()),
                phase: ReclaimPhase::Reclaimed,
                process_running: !self.pi_clients.is_empty() || any_reclaiming,
                alive_child_processes: alive_now,
                blockers: Vec::new(),
                message: msg,
                last_resume_latency_ms: self.last_pi_resume_latency_ms,
                last_resumed_session_id: self.last_pi_resumed_session_id.clone(),
                queued_prompts: queued.len(),
                auto_triggered: outcome.auto_triggered,
            }));

            for pending in queued {
                let fresh_thread = self
                    .db
                    .get_thread_metadata(&pending.thread.id, now)
                    .ok()
                    .flatten()
                    .unwrap_or(pending.thread);
                self.dispatch_pi_prompt(
                    &fresh_thread,
                    &pending.content,
                    pending.images,
                    pending.model_id,
                    pending.thinking_level,
                    pending.submitted_at,
                );
            }
            self.drain_pending_watches_for_parent(&tid, now);
        } else {
            let err_msg = outcome
                .error
                .unwrap_or_else(|| "回收 Pi 进程树失败".to_string());
            self.emit(CoreEvent::ProcessReclaimUpdated(ProcessReclaimReport {
                harness: HarnessKind::Pi,
                thread_id: Some(tid.clone()),
                phase: ReclaimPhase::Failed,
                process_running: !outcome.remaining_pids.is_empty()
                    || !self.pi_clients.is_empty()
                    || any_reclaiming,
                alive_child_processes: outcome.remaining_pids.len().max(alive_now),
                blockers: Vec::new(),
                message: err_msg.clone(),
                last_resume_latency_ms: self.last_pi_resume_latency_ms,
                last_resumed_session_id: self.last_pi_resumed_session_id.clone(),
                queued_prompts: queued.len(),
                auto_triggered: outcome.auto_triggered,
            }));
            self.emit(CoreEvent::Error {
                operation: "ReclaimIdleProcess".into(),
                message: err_msg.clone(),
            });
            for pending in queued {
                let idle = ThreadRunState::Idle;
                let _ = self.db.update_thread_state_and_metrics(
                    &pending.thread.id,
                    &idle,
                    &pending.thread.turn_metrics,
                    now,
                );
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: pending.thread.id.clone(),
                    state: idle,
                    turn_metrics: pending.thread.turn_metrics.clone(),
                });
                self.persist_and_emit_notice(
                    &pending.thread.id,
                    "pi-reclaim-err",
                    format!("旧 Pi 进程回收失败，暂存消息未发出：{err_msg}"),
                    now,
                );
            }
        }
    }

    pub(super) fn check_pi_auto_idle_reclaim(&mut self, now: i64) {
        let Some(timeout) = self.pi_idle_reclaim_timeout else {
            return;
        };
        if self.pi_clients.is_empty() {
            return;
        }
        let mut candidates: Vec<String> = self
            .pi_clients
            .keys()
            .filter(|tid| {
                self.pi_last_activity_at
                    .get(*tid)
                    .is_some_and(|last| last.elapsed() >= timeout)
            })
            .cloned()
            .collect();
        candidates.sort();

        for tid in candidates {
            let snapshot = self.collect_pi_reclaim_snapshot(&tid, now);
            match evaluate_shared_process_reclaim(&[snapshot]) {
                ReclaimDecision::Allowed => {
                    let _ = self.try_reclaim_pi_thread(&tid, true, now);
                }
                ReclaimDecision::Blocked(blockers) => {
                    let kinds: Vec<ReclaimBlockerKind> =
                        blockers.iter().map(|b| b.kind).collect();
                    let already_notified = self
                        .pi_auto_reclaim_blocked_kinds
                        .get(&tid)
                        .is_some_and(|prev| prev == &kinds);
                    if !already_notified {
                        let _ = self.try_reclaim_pi_thread(&tid, true, now);
                    }
                }
            }
        }
    }

    pub(super) fn collect_agy_reclaim_snapshot(
        &self,
        local_tid: &str,
        now: i64,
    ) -> (SessionReclaimSnapshot, AgyNativeStatus) {
        let meta = self.db.get_thread_metadata(local_tid, now).ok().flatten();
        let (title, native_session_id, db_pending_interactions) = match meta {
            Some(m) => (m.title, m.native_session_id, m.pending_interactions.len()),
            None => (local_tid.to_string(), None, 0),
        };
        let effective_sid = native_session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| self.agy_session_ids.get(local_tid).cloned());
        let resume_credential_persisted = native_session_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty());

        let pending_agy_local = self
            .pending_agy_interactions
            .values()
            .filter(|p| p.local_thread_id == local_tid)
            .count();
        let transport_pending = self
            .agy_clients
            .get(local_tid)
            .map_or(0, AgyClient::pending_server_request_count);
        let queued_messages = self
            .agy_lifecycles
            .get(local_tid)
            .map_or(0, ProcessLifecycleQueue::queued_prompt_count);
        let is_interrupting = self
            .agy_aborted_prompt_ids
            .get(local_tid)
            .is_some_and(|ids| !ids.is_empty());

        let detached_tasks = self
            .agy_background_trackers
            .get(local_tid)
            .map_or(0, AgyBackgroundTracker::active_task_count);
        let running_subagents = self
            .agy_background_trackers
            .get(local_tid)
            .map_or(0, AgyBackgroundTracker::running_subagent_count);
        let wake_observing = self
            .agy_wake_observers
            .get(local_tid)
            .is_some_and(AgyWakeObserver::is_observing);
        let native_status = effective_sid
            .as_deref()
            .map_or(AgyNativeStatus::Unknown, |sid| {
                self.agy_native_reader.read_conversation_status(sid)
            });
        let (mut background_tasks, mut background_detail) = evaluate_agy_background_gate(
            detached_tasks,
            running_subagents,
            wake_observing,
            native_status,
        );
        let (delegation_bg, delegation_detail) =
            self.active_delegation_or_watch_blocker_for_thread(local_tid);
        if delegation_bg > 0 {
            background_tasks = match background_tasks {
                BackgroundTasksState::Known(n) => {
                    BackgroundTasksState::Known(n.saturating_add(delegation_bg))
                }
                BackgroundTasksState::Unknown => BackgroundTasksState::Unknown,
            };
            background_detail = match (background_detail, delegation_detail) {
                (Some(existing), Some(extra)) => Some(format!("{existing}；{extra}")),
                (None, Some(extra)) => Some(extra),
                (existing, None) => existing,
            };
        }

        let snapshot = SessionReclaimSnapshot {
            thread_id: local_tid.to_string(),
            thread_title: title,
            native_session_id,
            resume_credential_persisted,
            has_active_turn: self.active_agy_turns.contains_key(local_tid),
            is_compacting: false,
            is_interrupting,
            pending_interactions: db_pending_interactions.max(pending_agy_local),
            pending_server_requests: transport_pending.max(pending_agy_local),
            background_tasks,
            background_detail,
            queued_messages,
            pending_steers: 0,
        };
        (snapshot, native_status)
    }

    pub(super) fn try_reclaim_agy_thread(
        &mut self,
        local_tid: &str,
        auto_triggered: bool,
        now: i64,
    ) -> Result<bool, Vec<crate::lifecycle::ReclaimBlocker>> {
        if self
            .agy_lifecycles
            .get(local_tid)
            .is_some_and(ProcessLifecycleQueue::is_reclaiming)
        {
            if !auto_triggered {
                self.emit_agy_reclaim_report(
                    Some(local_tid),
                    ReclaimPhase::Reclaiming,
                    Vec::new(),
                    "agy 空闲回收正在进行中，等待旧进程树归零…".to_string(),
                    false,
                );
            }
            return Ok(false);
        }

        if !self.agy_clients.contains_key(local_tid) {
            if let Some(lifecycle) = self.agy_lifecycles.get_mut(local_tid) {
                lifecycle.mark_stopped();
            }
            return Ok(false);
        }

        let (snapshot, native_status) = self.collect_agy_reclaim_snapshot(local_tid, now);
        self.emit_agy_background_status(local_tid, Some(native_status));

        match evaluate_shared_process_reclaim(&[snapshot]) {
            ReclaimDecision::Blocked(blockers) => {
                let summary = format_reclaim_blockers_summary(&blockers);
                let _ = self.db.append_journal_event(
                    Some(local_tid),
                    "agy.reclaim.blocked",
                    &serde_json::json!({
                        "auto_triggered": auto_triggered,
                        "native_status": native_status.code(),
                        "blocker_count": blockers.len(),
                        "summary": summary,
                    })
                    .to_string(),
                    now,
                );
                if auto_triggered {
                    let kinds: Vec<ReclaimBlockerKind> =
                        blockers.iter().map(|b| b.kind).collect();
                    self.agy_auto_reclaim_blocked_kinds
                        .insert(local_tid.to_string(), kinds);
                }
                self.emit_agy_reclaim_report(
                    Some(local_tid),
                    ReclaimPhase::Blocked,
                    blockers.clone(),
                    if auto_triggered {
                        format!("自动空闲回收被{summary}")
                    } else {
                        summary
                    },
                    auto_triggered,
                );
                Err(blockers)
            }
            ReclaimDecision::Allowed => {
                let lifecycle = self.agy_lifecycles.entry(local_tid.to_string()).or_default();
                lifecycle.mark_active();
                if lifecycle.begin_reclaim() != ReclaimTransition::BeginReclaim {
                    return Ok(false);
                }
                let Some(mut client) = self.agy_clients.remove(local_tid) else {
                    if let Some(q) = self.agy_lifecycles.get_mut(local_tid) {
                        q.finish_reclaim();
                    }
                    return Ok(false);
                };
                self.clear_agy_bili_spawn_fingerprint(local_tid);
                self.session_credentials
                    .revoke_for_thread(local_tid, Some(HarnessKind::Agy));
                let job = client.job();
                self.agy_session_ids.remove(local_tid);
                self.agy_config_options.remove(local_tid);
                self.agy_available_models.remove(local_tid);
                self.agy_prompt_image_support.remove(local_tid);
                self.agy_current_modes.remove(local_tid);
                self.agy_last_activity_at.remove(local_tid);
                self.agy_auto_reclaim_blocked_kinds.remove(local_tid);
                self.agy_aborted_prompt_ids.remove(local_tid);
                self.agy_background_trackers.remove(local_tid);
                self.agy_inflight_tools_by_wire_id.remove(local_tid);
                self.agy_wake_observers.remove(local_tid);
                self.emit_agy_background_status(local_tid, Some(AgyNativeStatus::Idle));

                self.emit_agy_reclaim_report(
                    Some(local_tid),
                    ReclaimPhase::Reclaiming,
                    Vec::new(),
                    if auto_triggered {
                        "空闲达阈值且原生状态确认 IDLE，正在自动停止 agy 并核对 Job 子进程归零…"
                            .to_string()
                    } else {
                        "全部后台与原生 IDLE 门禁通过，正在停止 agy 会话并核对 Job 子进程归零…"
                            .to_string()
                    },
                    auto_triggered,
                );

                let (tx, rx) = flume::bounded(1);
                let tid_owned = local_tid.to_string();
                let worker = thread::Builder::new()
                    .name("agy-reclaim-teardown".to_string())
                    .spawn(move || {
                        let started = Instant::now();
                        let shutdown_res = client.shutdown(Duration::from_secs(3));
                        let alive_pids_res = job.as_ref().map(|j| j.alive_pids());
                        let (ok, remaining_pids, error) =
                            evaluate_reclaim_teardown_result(shutdown_res, alive_pids_res);
                        let _ = tx.send(AgyReclaimTeardownOutcome {
                            thread_id: tid_owned,
                            ok,
                            remaining_pids,
                            error,
                            elapsed_ms: started.elapsed().as_millis() as u64,
                            auto_triggered,
                        });
                    })
                    .expect("failed to spawn agy-reclaim-teardown thread");
                self.agy_reclaim_done_rxs
                    .insert(local_tid.to_string(), rx);
                self.agy_reclaim_workers
                    .insert(local_tid.to_string(), worker);
                Ok(true)
            }
        }
    }

    pub(super) fn handle_agy_reclaim_idle_process(&mut self, now: i64) {
        let mut active_tids: Vec<String> = self.agy_clients.keys().cloned().collect();
        active_tids.sort();
        let any_reclaiming = self
            .agy_lifecycles
            .values()
            .any(ProcessLifecycleQueue::is_reclaiming);

        if active_tids.is_empty() {
            if any_reclaiming {
                self.emit_agy_reclaim_report(
                    None,
                    ReclaimPhase::Reclaiming,
                    Vec::new(),
                    "agy 空闲回收正在进行中，等待旧进程树归零…".to_string(),
                    false,
                );
            } else {
                self.sample_and_emit_memory();
                self.emit_agy_reclaim_report(
                    None,
                    ReclaimPhase::Idle,
                    Vec::new(),
                    "当前无活跃 agy ACP 进程，无需回收".to_string(),
                    false,
                );
            }
            return;
        }

        for tid in active_tids {
            let _ = self.try_reclaim_agy_thread(&tid, false, now);
        }
    }

    pub(super) fn handle_agy_reclaim_completed(&mut self, outcome: AgyReclaimTeardownOutcome, now: i64) {
        let tid = outcome.thread_id.clone();
        self.agy_reclaim_done_rxs.remove(&tid);
        if let Some(handle) = self.agy_reclaim_workers.remove(&tid) {
            let _ = handle.join();
        }
        let queued = self
            .agy_lifecycles
            .entry(tid.clone())
            .or_default()
            .finish_reclaim();
        self.sample_and_emit_memory();

        let _ = self.db.append_journal_event(
            Some(&tid),
            "agy.reclaim.completed",
            &serde_json::json!({
                "ok": outcome.ok,
                "remaining_pids": outcome.remaining_pids,
                "elapsed_ms": outcome.elapsed_ms,
                "queued_prompts": queued.len(),
                "auto_triggered": outcome.auto_triggered,
            })
            .to_string(),
            now,
        );

        let alive_now = self.current_agy_alive_child_count().unwrap_or(0);
        let any_reclaiming = self
            .agy_lifecycles
            .values()
            .any(ProcessLifecycleQueue::is_reclaiming);

        if outcome.ok {
            let msg = if queued.is_empty() {
                if outcome.auto_triggered {
                    format!(
                        "已自动回收 agy 空闲进程，Job 存活子进程 0（耗时 {} ms）",
                        outcome.elapsed_ms
                    )
                } else {
                    format!(
                        "已回收 agy 空闲进程，Job 存活子进程 0（耗时 {} ms）",
                        outcome.elapsed_ms
                    )
                }
            } else {
                format!(
                    "旧 agy 进程已归零，正在经 session/load 冷续原会话并发送 {} 条暂存消息…",
                    queued.len()
                )
            };
            self.emit(CoreEvent::ProcessReclaimUpdated(ProcessReclaimReport {
                harness: HarnessKind::Agy,
                thread_id: Some(tid.clone()),
                phase: ReclaimPhase::Reclaimed,
                process_running: !self.agy_clients.is_empty() || any_reclaiming,
                alive_child_processes: alive_now,
                blockers: Vec::new(),
                message: msg,
                last_resume_latency_ms: self.last_agy_resume_latency_ms,
                last_resumed_session_id: self.last_agy_resumed_session_id.clone(),
                queued_prompts: queued.len(),
                auto_triggered: outcome.auto_triggered,
            }));

            for pending in queued {
                let fresh_thread = self
                    .db
                    .get_thread_metadata(&pending.thread.id, now)
                    .ok()
                    .flatten()
                    .unwrap_or(pending.thread);
                self.dispatch_agy_prompt(
                    &fresh_thread,
                    &pending.content,
                    pending.images,
                    pending.model_id,
                    pending.thinking_level,
                    pending.submitted_at,
                );
            }
            self.drain_pending_watches_for_parent(&tid, now);
        } else {
            let err_msg = outcome
                .error
                .unwrap_or_else(|| "回收 agy 进程树失败".to_string());
            self.emit(CoreEvent::ProcessReclaimUpdated(ProcessReclaimReport {
                harness: HarnessKind::Agy,
                thread_id: Some(tid.clone()),
                phase: ReclaimPhase::Failed,
                process_running: !outcome.remaining_pids.is_empty()
                    || !self.agy_clients.is_empty()
                    || any_reclaiming,
                alive_child_processes: outcome.remaining_pids.len().max(alive_now),
                blockers: Vec::new(),
                message: err_msg.clone(),
                last_resume_latency_ms: self.last_agy_resume_latency_ms,
                last_resumed_session_id: self.last_agy_resumed_session_id.clone(),
                queued_prompts: queued.len(),
                auto_triggered: outcome.auto_triggered,
            }));
            self.emit(CoreEvent::Error {
                operation: "ReclaimIdleProcess".into(),
                message: err_msg.clone(),
            });
            for pending in queued {
                let idle = ThreadRunState::Idle;
                let _ = self.db.update_thread_state_and_metrics(
                    &pending.thread.id,
                    &idle,
                    &pending.thread.turn_metrics,
                    now,
                );
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: pending.thread.id.clone(),
                    state: idle,
                    turn_metrics: pending.thread.turn_metrics.clone(),
                });
                self.persist_and_emit_notice(
                    &pending.thread.id,
                    "agy-reclaim-err",
                    format!("旧 agy 进程回收失败，暂存消息未发出：{err_msg}"),
                    now,
                );
            }
        }
    }

    pub(super) fn check_agy_auto_idle_reclaim(&mut self, now: i64) {
        let Some(timeout) = self.agy_idle_reclaim_timeout else {
            return;
        };
        if self.agy_clients.is_empty() {
            return;
        }
        let mut candidates: Vec<String> = self
            .agy_clients
            .keys()
            .filter(|tid| {
                self.agy_last_activity_at
                    .get(*tid)
                    .is_some_and(|last| last.elapsed() >= timeout)
            })
            .cloned()
            .collect();
        candidates.sort();

        for tid in candidates {
            let (snapshot, native_status) = self.collect_agy_reclaim_snapshot(&tid, now);
            self.emit_agy_background_status(&tid, Some(native_status));
            match evaluate_shared_process_reclaim(&[snapshot]) {
                ReclaimDecision::Allowed => {
                    let _ = self.try_reclaim_agy_thread(&tid, true, now);
                }
                ReclaimDecision::Blocked(blockers) => {
                    let kinds: Vec<ReclaimBlockerKind> =
                        blockers.iter().map(|b| b.kind).collect();
                    let already_notified = self
                        .agy_auto_reclaim_blocked_kinds
                        .get(&tid)
                        .is_some_and(|prev| prev == &kinds);
                    if !already_notified {
                        let _ = self.try_reclaim_agy_thread(&tid, true, now);
                    }
                }
            }
        }
    }

    pub(super) fn handle_reclaim_idle_process(&mut self, harness: HarnessKind, now: i64) {
        if harness == HarnessKind::Pi {
            self.handle_pi_reclaim_idle_process(now);
            return;
        }
        if harness == HarnessKind::Agy {
            self.handle_agy_reclaim_idle_process(now);
            return;
        }
        if harness != HarnessKind::Codex {
            self.emit(CoreEvent::ProcessReclaimUpdated(ProcessReclaimReport {
                harness,
                thread_id: None,
                phase: ReclaimPhase::Idle,
                process_running: false,
                alive_child_processes: 0,
                blockers: Vec::new(),
                message: format!("当前版本仅托管 Codex / Pi 进程回收（{} 尚未接入）", harness.label()),
                last_resume_latency_ms: None,
                last_resumed_session_id: None,
                queued_prompts: 0,
                auto_triggered: false,
            }));
            return;
        }

        if self.codex_lifecycle.is_reclaiming() {
            self.emit_reclaim_report(
                ReclaimPhase::Reclaiming,
                Vec::new(),
                "空闲回收正在进行中，等待旧进程树归零…".to_string(),
            );
            return;
        }

        if self.codex_client.is_none() {
            self.codex_lifecycle.mark_stopped();
            self.sample_and_emit_memory();
            self.emit_reclaim_report(
                ReclaimPhase::Idle,
                Vec::new(),
                "当前无活跃 Codex 进程，无需回收".to_string(),
            );
            return;
        }

        let snapshots = self.collect_codex_reclaim_snapshots(now);
        match evaluate_shared_process_reclaim(&snapshots) {
            ReclaimDecision::Blocked(blockers) => {
                let summary = format_reclaim_blockers_summary(&blockers);
                let _ = self.db.append_journal_event(
                    None,
                    "codex.reclaim.blocked",
                    &serde_json::json!({
                        "blocker_count": blockers.len(),
                        "summary": summary,
                    })
                    .to_string(),
                    now,
                );
                self.emit_reclaim_report(ReclaimPhase::Blocked, blockers, summary);
            }
            ReclaimDecision::Allowed => {
                if self.codex_lifecycle.begin_reclaim() != ReclaimTransition::BeginReclaim {
                    return;
                }
                let Some(mut client) = self.codex_client.take() else {
                    self.codex_lifecycle.finish_reclaim();
                    return;
                };
                self.clear_codex_bili_spawn_fingerprint();
                let job = client.job();
                self.attached_native_threads.clear();
                self.codex_hosted_threads.clear();
                self.compacting_threads.clear();
                self.interrupting_turns.clear();
                self.active_background_tasks.clear();
                self.cancelled_codex_turns.clear();
                self.codex_cancelled_unconfirmed_launches.clear();

                self.emit_reclaim_report(
                    ReclaimPhase::Reclaiming,
                    Vec::new(),
                    "门禁通过，正在停止 Codex 并核对 Job 子进程归零…".to_string(),
                );

                let (tx, rx) = flume::bounded(1);
                let worker = thread::Builder::new()
                    .name("codex-reclaim-teardown".to_string())
                    .spawn(move || {
                        let started = Instant::now();
                        client.clear_pending_server_requests();
                        let shutdown_res = client.shutdown(Duration::from_secs(3));
                        let alive_pids_res = job.as_ref().map(|j| j.alive_pids());
                        let (ok, remaining_pids, error) =
                            evaluate_reclaim_teardown_result(shutdown_res, alive_pids_res);
                        let _ = tx.send(ReclaimTeardownOutcome {
                            ok,
                            remaining_pids,
                            error,
                            elapsed_ms: started.elapsed().as_millis() as u64,
                        });
                    })
                    .expect("failed to spawn codex-reclaim-teardown thread");
                self.reclaim_done_rx = Some(rx);
                self.reclaim_worker = Some(worker);
            }
        }
    }

    pub(super) fn handle_reclaim_completed(&mut self, outcome: ReclaimTeardownOutcome, now: i64) {
        self.reclaim_done_rx = None;
        if let Some(handle) = self.reclaim_worker.take() {
            let _ = handle.join();
        }
        let queued = self.codex_lifecycle.finish_reclaim();
        self.sample_and_emit_memory();

        let _ = self.db.append_journal_event(
            None,
            "codex.reclaim.completed",
            &serde_json::json!({
                "ok": outcome.ok,
                "remaining_pids": outcome.remaining_pids,
                "elapsed_ms": outcome.elapsed_ms,
                "queued_prompts": queued.len(),
            })
            .to_string(),
            now,
        );

        if outcome.ok {
            let msg = if queued.is_empty() {
                format!(
                    "已回收空闲进程，存活子进程 0（耗时 {} ms）",
                    outcome.elapsed_ms
                )
            } else {
                format!(
                    "旧进程已归零，正在恢复原会话并发送 {} 条暂存消息…",
                    queued.len()
                )
            };
            self.emit(CoreEvent::ProcessReclaimUpdated(ProcessReclaimReport {
                harness: HarnessKind::Codex,
                thread_id: None,
                phase: ReclaimPhase::Reclaimed,
                process_running: false,
                alive_child_processes: 0,
                blockers: Vec::new(),
                message: msg,
                last_resume_latency_ms: self.last_resume_latency_ms,
                last_resumed_session_id: self.last_resumed_session_id.clone(),
                queued_prompts: queued.len(),
                auto_triggered: false,
            }));
        } else {
            let err_msg = outcome
                .error
                .unwrap_or_else(|| "回收 Codex 进程树失败".to_string());
            self.emit(CoreEvent::ProcessReclaimUpdated(ProcessReclaimReport {
                harness: HarnessKind::Codex,
                thread_id: None,
                phase: ReclaimPhase::Failed,
                process_running: !outcome.remaining_pids.is_empty(),
                alive_child_processes: outcome.remaining_pids.len(),
                blockers: Vec::new(),
                message: err_msg.clone(),
                last_resume_latency_ms: self.last_resume_latency_ms,
                last_resumed_session_id: self.last_resumed_session_id.clone(),
                queued_prompts: queued.len(),
                auto_triggered: false,
            }));
            self.emit(CoreEvent::Error {
                operation: "ReclaimIdleProcess".into(),
                message: err_msg,
            });
        }

        // Dispatch any prompts buffered while the old process was shutting down.
        for pending in queued {
            let fresh_thread = self
                .db
                .get_thread_metadata(&pending.thread.id, now)
                .ok()
                .flatten()
                .unwrap_or(pending.thread);
            self.dispatch_codex_prompt(
                &fresh_thread,
                &pending.content,
                pending.images,
                pending.model_id,
                pending.thinking_level,
                pending.submitted_at,
            );
        }
        self.drain_all_pending_watches(now);
    }
}

pub(super) fn evaluate_reclaim_teardown_result(
    shutdown_res: Result<(), HarnessError>,
    alive_pids_res: Option<Result<Vec<u32>, crate::process::JobError>>,
) -> (bool, Vec<u32>, Option<String>) {
    match shutdown_res {
        Err(err) => {
            let (rem, detail) = match alive_pids_res {
                Some(Ok(pids)) => (pids, err.message),
                Some(Err(job_err)) => (
                    Vec::new(),
                    format!("{}；且核对 Job Object 失败：{}", err.message, job_err.message),
                ),
                None => (Vec::new(), err.message),
            };
            (false, rem, Some(detail))
        }
        Ok(()) => match alive_pids_res {
            None => (true, Vec::new(), None),
            Some(Ok(pids)) if pids.is_empty() => (true, Vec::new(), None),
            Some(Ok(pids)) => (
                false,
                pids.clone(),
                Some(format!("Job Object 仍有存活子进程：{pids:?}")),
            ),
            Some(Err(job_err)) => (
                false,
                Vec::new(),
                Some(format!(
                    "核对 Job Object 存活子进程失败，无法确认已归零：{}",
                    job_err.message
                )),
            ),
        },
    }
}
