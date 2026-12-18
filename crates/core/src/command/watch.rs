//! Watch registration, terminal settlement evaluation, and coalesced watch wake delivery.

use super::*;

impl CoreWorker {
    pub(super) fn build_target_settlement_context(
        &mut self,
        target_thread_id: &str,
        meta: &ThreadSummary,
    ) -> TargetSettlementContext {
        let has_active_foreground_turn = self.active_turns.contains_key(target_thread_id)
            || self.pending_turn_launches.has_pending(target_thread_id)
            || self.active_pi_turns.contains_key(target_thread_id)
            || self.active_agy_turns.contains_key(target_thread_id);
        let has_pending_interactions = meta.has_pending_interactions()
            || self
                .pending_server_requests
                .values()
                .any(|p| p.local_thread_id == target_thread_id)
            || self
                .pending_pi_interactions
                .values()
                .any(|p| p.local_thread_id == target_thread_id)
            || self
                .pending_agy_interactions
                .values()
                .any(|p| p.local_thread_id == target_thread_id);

        let (agy_detached_tasks, agy_running_subagents, agy_wake_observing, agy_native_status) =
            if meta.harness == HarnessKind::Agy {
                let detached = self
                    .agy_background_trackers
                    .get(target_thread_id)
                    .map_or(0, AgyBackgroundTracker::active_task_count);
                let subagents = self
                    .agy_background_trackers
                    .get(target_thread_id)
                    .map_or(0, AgyBackgroundTracker::running_subagent_count);
                let observing = self
                    .agy_wake_observers
                    .get(target_thread_id)
                    .is_some_and(AgyWakeObserver::is_observing);
                let native_sid = self
                    .agy_session_ids
                    .get(target_thread_id)
                    .cloned()
                    .or_else(|| meta.native_session_id.clone());
                let native_status = native_sid
                    .as_deref()
                    .map(|sid| self.agy_native_reader.read_conversation_status(sid))
                    .unwrap_or(AgyNativeStatus::Unknown);
                if let Some(obs) = self.agy_wake_observers.get_mut(target_thread_id) {
                    obs.set_last_native_status(native_status);
                }
                (detached, subagents, observing, native_status)
            } else {
                (0, 0, false, AgyNativeStatus::Idle)
            };

        TargetSettlementContext {
            harness: meta.harness,
            has_pending_interactions,
            has_active_foreground_turn,
            agy_detached_tasks,
            agy_running_subagents,
            agy_wake_observing,
            agy_native_status,
        }
    }

    pub(super) fn evaluate_initial_terminal_for_watch(
        &mut self,
        target_thread_id: &str,
        now: i64,
    ) -> Option<InitialTerminalSnapshot> {
        let meta = self.db.get_thread_metadata(target_thread_id, now).ok().flatten()?;
        let ctx = self.build_target_settlement_context(target_thread_id, &meta);
        if ctx.has_pending_interactions || ctx.has_active_foreground_turn {
            return None;
        }
        if let Some(ref del_id) = meta.delegation_request_id
            && let Ok(Some(del)) = get_delegation(&self.db, del_id)
            && let Some(outcome) = WatchTerminalOutcome::from_delegation_phase(del.phase)
        {
            if meta.harness == HarnessKind::Agy
                && outcome == WatchTerminalOutcome::Succeeded
                && !can_settle_watch_for_target(&ctx)
            {
                return None;
            }
            let cursor = del.result_cursor_seq.or_else(|| {
                self.db
                    .read_thread_result(target_thread_id, 64)
                    .ok()
                    .and_then(|v| v.result.map(|r| r.item_seq).or(v.latest_seq))
            });
            return Some(InitialTerminalSnapshot {
                outcome,
                result_cursor_seq: cursor,
                failure_reason: del.error_message,
            });
        }
        if meta.state == ThreadRunState::Completed && can_settle_watch_for_target(&ctx) {
            let cursor = self
                .db
                .read_thread_result(target_thread_id, 64)
                .ok()
                .and_then(|v| v.result.map(|r| r.item_seq).or(v.latest_seq));
            return Some(InitialTerminalSnapshot {
                outcome: WatchTerminalOutcome::Succeeded,
                result_cursor_seq: cursor,
                failure_reason: None,
            });
        }
        None
    }

    pub(super) fn register_watch_and_maybe_drain(
        &mut self,
        req: &RegisterWatchRequest,
        now: i64,
    ) -> Result<crate::watch::RegisterWatchOutcome, crate::watch::WatchError> {
        let initial = self.evaluate_initial_terminal_for_watch(&req.target_thread_id, now);
        let outcome = register_watch(&mut self.db, req, initial.as_ref(), now)?;
        if outcome.record().state == WatchState::PendingDelivery {
            let parent_tid = outcome.record().notify_thread_id.clone();
            self.drain_pending_watches_for_parent(&parent_tid, now);
            if let Ok(Some(refreshed)) = get_watch(&self.db, &outcome.record().id) {
                return Ok(if outcome.is_existing() {
                    crate::watch::RegisterWatchOutcome::Existing(refreshed)
                } else {
                    crate::watch::RegisterWatchOutcome::Created(refreshed)
                });
            }
        }
        Ok(outcome)
    }

    pub(super) fn handle_thread_watch_tool(
        &mut self,
        caller: &VerifiedToolCaller,
        arguments: &serde_json::Value,
        now: i64,
    ) -> CodexDynamicToolCallResponse {
        let raw_target = arguments
            .get("target_thread_id")
            .or_else(|| arguments.get("thread_id"))
            .or_else(|| arguments.get("uri"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(raw_target) = raw_target else {
            return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                "ok": false,
                "status_code": 400,
                "error": "invalid_arguments",
                "message": "thread_watch requires non-empty 'target_thread_id' or 'thread_id'",
                "caller_thread_id": caller.thread_id,
            }));
        };
        let parsed = match parse_thread_reference_target(raw_target) {
            Ok(t) => t,
            Err(msg) => {
                return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                    "ok": false,
                    "status_code": 400,
                    "error": "invalid_arguments",
                    "message": msg,
                    "caller_thread_id": caller.thread_id,
                }));
            }
        };
        let Some(target_meta) = self
            .db
            .get_thread_metadata(&parsed.thread_id, now)
            .ok()
            .flatten()
        else {
            return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                "ok": false,
                "status_code": 404,
                "error": "not_found",
                "message": format!("target thread '{}' not found", parsed.thread_id),
                "caller_thread_id": caller.thread_id,
            }));
        };

        let notify_thread_id = arguments
            .get("notify_thread_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| caller.thread_id.clone());
        let timeout_ms = match arguments
            .get("timeout_ms")
            .or_else(|| arguments.get("watch_timeout_ms"))
        {
            None | Some(serde_json::Value::Null) => None,
            Some(v) => match v.as_i64() {
                Some(ms) => Some(ms),
                None => {
                    return CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                        "ok": false,
                        "status_code": 400,
                        "error": "invalid_arguments",
                        "message": "argument 'timeout_ms' must be an integer",
                        "caller_thread_id": caller.thread_id,
                    }));
                }
            },
        };
        let delegation_request_id = arguments
            .get("delegation_request_id")
            .or_else(|| arguments.get("delegation_id"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or(target_meta.delegation_request_id);

        let req = RegisterWatchRequest {
            delegation_request_id,
            target_thread_id: target_meta.id,
            target_host_id: parsed.host_id,
            notify_thread_id,
            timeout_ms,
        };
        match self.register_watch_and_maybe_drain(&req, now) {
            Ok(outcome) => {
                let deduplicated = outcome.is_existing();
                let watch = outcome.record();
                let already_terminal = watch.terminal_outcome.is_some();
                CodexDynamicToolCallResponse::ok_json(&serde_json::json!({
                    "ok": true,
                    "deduplicated": deduplicated,
                    "already_terminal": already_terminal,
                    "caller_thread_id": caller.thread_id,
                    "watch": watch,
                }))
            }
            Err(err) => CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                "ok": false,
                "status_code": err.status_code(),
                "error": err.to_string(),
                "caller_thread_id": caller.thread_id,
            })),
        }
    }

    pub(super) fn on_target_thread_terminal(
        &mut self,
        target_thread_id: &str,
        outcome: WatchTerminalOutcome,
        reason: Option<&str>,
        now: i64,
    ) {
        let has_local_watch = has_armed_watch_for_target(&self.db, target_thread_id);
        let has_remote_watch = self.has_remote_watch_for_target(target_thread_id);
        if !has_local_watch && !has_remote_watch {
            return;
        }
        let Some(meta) = self
            .db
            .get_thread_metadata(target_thread_id, now)
            .ok()
            .flatten()
        else {
            return;
        };
        let ctx = self.build_target_settlement_context(target_thread_id, &meta);
        // `needsInput` (pending approvals / questions) NEVER consumes a watch.
        if ctx.has_pending_interactions {
            return;
        }
        // For agy natural completion, strictly enforce Gate-4 zero + confirmed native Idle.
        if meta.harness == HarnessKind::Agy
            && outcome == WatchTerminalOutcome::Succeeded
            && !can_settle_watch_for_target(&ctx)
        {
            return;
        }

        let result_cursor_seq = self
            .db
            .read_thread_result(target_thread_id, 64)
            .ok()
            .and_then(|v| v.result.map(|r| r.item_seq).or(v.latest_seq));

        if has_remote_watch {
            self.dispatch_remote_watch_terminal_callbacks(
                target_thread_id,
                outcome,
                result_cursor_seq,
                reason,
                now,
            );
        }

        if !has_local_watch {
            return;
        }
        let Ok(settled) = settle_armed_watches_for_target(
            &mut self.db,
            target_thread_id,
            outcome,
            result_cursor_seq,
            reason,
            now,
        ) else {
            return;
        };
        if settled.is_empty() {
            return;
        }
        let mut parents: Vec<String> = Vec::new();
        for w in settled {
            if !parents.contains(&w.notify_thread_id) {
                parents.push(w.notify_thread_id);
            }
        }
        for parent_tid in parents {
            self.drain_pending_watches_for_parent(&parent_tid, now);
        }
    }

    pub(super) fn is_thread_busy_for_watch_wake(&self, thread_id: &str, harness: HarnessKind) -> bool {
        if self.in_flight_watch_wakes.contains_key(thread_id)
            || self.active_turns.contains_key(thread_id)
            || self.pending_turn_launches.has_pending(thread_id)
            || self.interrupting_turns.contains_key(thread_id)
            || self.compacting_threads.contains(thread_id)
            || self.active_pi_turns.contains_key(thread_id)
            || self.pi_compacting_threads.contains(thread_id)
            || self
                .pi_aborted_turn_tokens
                .get(thread_id)
                .is_some_and(|q| !q.is_empty())
            || self.active_agy_turns.contains_key(thread_id)
            || self
                .agy_aborted_prompt_ids
                .get(thread_id)
                .is_some_and(|s| !s.is_empty())
            || self
                .agy_background_trackers
                .get(thread_id)
                .is_some_and(AgyBackgroundTracker::has_active_work)
            || self
                .agy_wake_observers
                .get(thread_id)
                .is_some_and(AgyWakeObserver::is_observing)
            || self
                .pending_server_requests
                .values()
                .any(|p| p.local_thread_id == thread_id)
            || self
                .pending_pi_interactions
                .values()
                .any(|p| p.local_thread_id == thread_id)
            || self
                .pending_agy_interactions
                .values()
                .any(|p| p.local_thread_id == thread_id)
        {
            return true;
        }
        match harness {
            HarnessKind::Codex => self.codex_lifecycle.is_reclaiming(),
            HarnessKind::Pi => self
                .pi_lifecycles
                .get(thread_id)
                .is_some_and(ProcessLifecycleQueue::is_reclaiming),
            HarnessKind::Agy => self
                .agy_lifecycles
                .get(thread_id)
                .is_some_and(ProcessLifecycleQueue::is_reclaiming),
        }
    }

    pub(super) fn drain_all_pending_watches(&mut self, now: i64) {
        let Ok(parent_ids) = list_ready_pending_notify_thread_ids(&self.db, now) else {
            return;
        };
        for parent_tid in parent_ids {
            self.drain_pending_watches_for_parent(&parent_tid, now);
        }
    }

    pub(super) fn drain_pending_watches_for_parent(&mut self, notify_thread_id: &str, now: i64) {
        let parent_meta = match self.db.get_thread_metadata(notify_thread_id, now) {
            Ok(Some(meta)) => meta,
            Ok(None) => {
                // Parent thread no longer exists -> mark its PendingDelivery watches Undeliverable.
                if let Ok(pending) = list_watches(
                    &self.db,
                    &WatchListFilter {
                        target_thread_id: None,
                        notify_thread_id: Some(notify_thread_id.to_string()),
                        delegation_request_id: None,
                        state: Some(WatchState::PendingDelivery),
                        include_terminal: false,
                        limit: Some(100),
                    },
                ) {
                    let ids: Vec<String> = pending.into_iter().map(|w| w.id).collect();
                    let _ = mark_watches_undeliverable(
                        &mut self.db,
                        &ids,
                        "被通知父会话已不存在，无法投递 Watch 唤醒",
                        now,
                    );
                }
                return;
            }
            Err(_) => return,
        };

        if parent_meta.has_pending_interactions()
            || self.is_thread_busy_for_watch_wake(notify_thread_id, parent_meta.harness)
        {
            return;
        }
        if !self.has_harness_factory(parent_meta.harness) {
            return;
        }

        let Ok(claimed) = claim_pending_watches_for_parent(&mut self.db, notify_thread_id, now)
        else {
            return;
        };
        if claimed.is_empty() {
            return;
        }

        let watch_ids: Vec<String> = claimed.iter().map(|w| w.id.clone()).collect();
        let items: Vec<(crate::watch::WatchRecord, Option<String>)> = claimed
            .into_iter()
            .map(|w| {
                let title = self
                    .db
                    .get_thread_metadata(&w.target_thread_id, now)
                    .ok()
                    .flatten()
                    .map(|m| m.title);
                (w, title)
            })
            .collect();
        let wake_message = format_watch_wake_message(&items);
        let wake_digest = crate::peer::sha256_hex(wake_message.as_bytes());
        let already_posted = !watch_ids.is_empty()
            && watch_ids.iter().all(|wid| {
                get_watch_delivery_retry_state(&self.db, wid)
                    .ok()
                    .flatten()
                    .and_then(|st| st.last_posted_wake_digest)
                    .as_deref()
                    == Some(wake_digest.as_str())
            });
        let origin = SubmitOrigin::WatchWake {
            watch_ids: watch_ids.clone(),
        };

        let submitted_thread = if already_posted {
            parent_meta
        } else {
            let (submitted_thread, user_item, created_new_thread) = match self.db.submit_prompt(
                &parent_meta.workspace_id,
                Some(&parent_meta.id),
                &wake_message,
                parent_meta.harness,
                parent_meta.model_id.as_deref(),
                parent_meta.thinking_level,
                &origin,
                now,
            ) {
                Ok(res) => res,
                Err(err) => {
                    let err_msg = err.to_string();
                    if let Ok(report) = record_watch_delivery_failure(
                        &mut self.db,
                        &watch_ids,
                        Some(&err_msg),
                        None,
                        now,
                    ) && !report.tripped_undeliverable.is_empty()
                    {
                        self.persist_watch_circuit_breaker_notice(
                            notify_thread_id,
                            &err_msg,
                            now,
                        );
                    }
                    return;
                }
            };
            self.emit(CoreEvent::PromptSubmitted {
                thread: submitted_thread.clone(),
                user_item,
                created_new_thread,
                origin,
            });
            submitted_thread
        };

        self.in_flight_watch_wakes.insert(
            submitted_thread.id.clone(),
            InFlightWatchWake {
                watch_ids,
                harness: submitted_thread.harness,
                codex_launch_id: None,
                dispatch_attempted: false,
                wake_digest: Some(wake_digest),
            },
        );

        let model_id = submitted_thread.model_id.clone();
        let thinking_level = submitted_thread.thinking_level;
        self.enqueue_and_dispatch_prompt(
            submitted_thread,
            wake_message,
            model_id,
            thinking_level,
            now,
        );
    }

    pub(super) fn complete_in_flight_watch_wake_delivered(
        &mut self,
        parent_thread_id: &str,
        evidence: &NativeAcceptanceEvidence,
        now: i64,
    ) {
        let Some(in_flight) = self.in_flight_watch_wakes.remove(parent_thread_id) else {
            return;
        };
        if let Err(err) = mark_watches_delivered(
            &mut self.db,
            &in_flight.watch_ids,
            in_flight.harness,
            evidence,
            now,
        ) {
            let _ = mark_watches_undeliverable(
                &mut self.db,
                &in_flight.watch_ids,
                &format!("唤醒已提交但原生受理证据校验失败：{err}"),
                now,
            );
        }
    }

    pub(super) fn persist_watch_circuit_breaker_notice(
        &mut self,
        parent_thread_id: &str,
        reason: &str,
        now: i64,
    ) {
        self.persist_and_emit_notice(
            parent_thread_id,
            "watch-delivery-failed",
            format!(
                "Watch 唤醒投递连续失败 {MAX_WATCH_DELIVERY_FAILURES} 次，已熔断停止重试：{reason}"
            ),
            now,
        );
    }

    pub(super) fn revert_in_flight_watch_wake_to_pending(
        &mut self,
        parent_thread_id: &str,
        reason: &str,
        now: i64,
    ) -> WatchWakeFailureAction {
        let Some(in_flight) = self.in_flight_watch_wakes.remove(parent_thread_id) else {
            return WatchWakeFailureAction::NotAWatchWake;
        };
        match record_watch_delivery_failure(
            &mut self.db,
            &in_flight.watch_ids,
            Some(reason),
            in_flight.wake_digest.as_deref(),
            now,
        ) {
            Ok(report) if !report.tripped_undeliverable.is_empty() => {
                self.persist_watch_circuit_breaker_notice(parent_thread_id, reason, now);
                WatchWakeFailureAction::CircuitBroken
            }
            _ => WatchWakeFailureAction::RetryScheduled,
        }
    }

    pub(super) fn handle_in_flight_watch_wake_on_disconnect(
        &mut self,
        parent_thread_id: &str,
        harness_label: &str,
        reason: &str,
        now: i64,
    ) {
        let Some(in_flight) = self.in_flight_watch_wakes.remove(parent_thread_id) else {
            return;
        };
        if in_flight.dispatch_attempted {
            let _ = mark_watches_undeliverable(
                &mut self.db,
                &in_flight.watch_ids,
                &format!("{harness_label} 唤醒派发途中连接断开，受理未知（未自动重发）：{reason}"),
                now,
            );
        } else if let Ok(report) = record_watch_delivery_failure(
            &mut self.db,
            &in_flight.watch_ids,
            Some(reason),
            in_flight.wake_digest.as_deref(),
            now,
        ) && !report.tripped_undeliverable.is_empty()
        {
            self.persist_watch_circuit_breaker_notice(parent_thread_id, reason, now);
        }
    }

    pub(super) fn fail_in_flight_watch_wake_undeliverable(
        &mut self,
        parent_thread_id: &str,
        reason: &str,
        now: i64,
    ) {
        let Some(in_flight) = self.in_flight_watch_wakes.remove(parent_thread_id) else {
            return;
        };
        let _ = mark_watches_undeliverable(&mut self.db, &in_flight.watch_ids, reason, now);
    }
}
