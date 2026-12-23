//! Codex event stream handling and dynamic tool call dispatch/replies.

use super::*;
use crate::harness::codex::CodexServerRequestKind;
use crate::model::InteractionResolution;

/// Returns `true` when a Codex `warning` notification is a static configuration warning
/// (e.g. unrecognized/deprecated `config.toml` settings) that should be surfaced as a
/// non-intrusive toast rather than persisted into the session transcript (`WO-057`).
pub(crate) fn is_codex_config_warning(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("unrecognized configuration setting")
        || lower.contains("config.toml")
        || lower.contains("deprecated setting")
        || lower.contains("deprecated configuration")
        || lower.contains("unknown configuration")
        || lower.contains("invalid configuration")
}

impl CoreWorker {
    pub(super) fn send_codex_dynamic_tool_reply(
        &mut self,
        rpc: &CodexRpcHandle,
        request_key: &str,
        response: &CodexDynamicToolCallResponse,
    ) {
        self.prune_finished_dispatch_workers();
        match rpc.try_respond_dynamic_tool_call_or_defer(request_key, response) {
            Ok(None) => {}
            Ok(Some(encoded)) => {
                let rpc_bg = rpc.clone();
                let handle = thread::Builder::new()
                    .name("codex-tool-reply".to_string())
                    .spawn(move || {
                        let _ = rpc_bg.send_encoded_reply_reliable(encoded);
                    })
                    .expect("failed to spawn codex-tool-reply worker");
                self.codex_dispatch_workers.push(handle);
            }
            Err(_) => {}
        }
    }

    pub(super) fn handle_codex_dynamic_tool_call(
        &mut self,
        req: CodexDynamicToolCallRequest,
        now: i64,
    ) {
        let binding = CodexToolCallBinding::new(
            req.connection_generation,
            &req.thread_id,
            &req.turn_id,
            &req.call_id,
        );

        let Some(client) = self.codex_client.as_ref() else {
            return;
        };
        let live_generation = client.connection_generation();
        if binding.connection_generation != live_generation {
            // Stale callback from a superseded Codex connection generation: drop silently.
            return;
        }
        let Ok(rpc) = client.rpc_handle() else {
            return;
        };

        // Caller identity MUST come solely from protocol wire `threadId`, never from `arguments`.
        let Some(caller_local_tid) = self.resolve_local_thread_id(&binding.native_thread_id) else {
            let err_resp = CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                "ok": false,
                "status_code": 404,
                "error": "unknown_caller_thread",
                "message": "protocol threadId does not map to any known local workbench thread",
            }));
            self.send_codex_dynamic_tool_reply(&rpc, &req.request_key, &err_resp);
            return;
        };

        let is_cancelled_turn = self
            .cancelled_codex_turns
            .get(&caller_local_tid)
            .is_some_and(|turns| turns.contains(&binding.turn_id));
        let has_unconfirmed_cancel = self
            .codex_cancelled_unconfirmed_launches
            .get(&caller_local_tid)
            .copied()
            .unwrap_or(0)
            > 0;

        let valid_live_turn = if is_cancelled_turn || binding.turn_id.trim().is_empty() {
            false
        } else if let Some(active) = self.active_turns.get(&caller_local_tid) {
            if active.connection_generation != live_generation {
                false
            } else if active.turn_id.trim().is_empty() {
                !has_unconfirmed_cancel
                    && binding.matches_live_turn(live_generation, &active.native_thread_id, None)
            } else {
                binding.matches_live_turn(
                    live_generation,
                    &active.native_thread_id,
                    Some(&active.turn_id),
                )
            }
        } else {
            false
        };

        if !valid_live_turn {
            let _ = self.db.append_journal_event(
                Some(&caller_local_tid),
                "codex.tool_call.rejected_stale_binding",
                &serde_json::json!({
                    "binding": binding,
                    "tool": req.tool,
                    "cancelled_turn": is_cancelled_turn,
                    "has_unconfirmed_cancel": has_unconfirmed_cancel,
                })
                .to_string(),
                now,
            );
            let err_resp = CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                "ok": false,
                "status_code": 409,
                "error": "stale_turn_binding",
                "message": "rejected dynamic tool call from cancelled or inactive turn",
                "caller_thread_id": caller_local_tid,
                "turn_id": req.turn_id,
                "call_id": req.call_id,
            }));
            self.send_codex_dynamic_tool_reply(&rpc, &req.request_key, &err_resp);
            return;
        }

        let Some(caller_meta) = self
            .db
            .get_thread_metadata(&caller_local_tid, now)
            .ok()
            .flatten()
        else {
            let err_resp = CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                "ok": false,
                "status_code": 404,
                "error": "caller_thread_missing",
                "message": "caller thread metadata missing from SQLite",
            }));
            self.send_codex_dynamic_tool_reply(&rpc, &req.request_key, &err_resp);
            return;
        };

        let caller = VerifiedToolCaller::for_codex(
            caller_local_tid.clone(),
            binding.native_thread_id.clone(),
            caller_meta.workspace_id,
        );
        self.record_child_turn_activity(&caller_local_tid);
        if self.try_dispatch_remote_codex_tool(
            &caller,
            req.tool.trim(),
            &req.arguments,
            rpc.clone(),
            req.request_key.clone(),
            now,
        ) {
            return;
        }
        let response = if req.tool.trim() == "thread_watch" {
            self.handle_thread_watch_tool(&caller, &req.arguments, now)
        } else {
            let base = execute_dynamic_tool_call(&mut self.db, &caller, &req.tool, &req.arguments, now);
            if req.tool.trim() == "delegate_start" {
                self.maybe_dispatch_registered_delegation(&caller, &req.arguments, base, now)
            } else {
                base
            }
        };

        let _ = self.db.append_journal_event(
            Some(&caller_local_tid),
            "codex.tool_call.handled",
            &serde_json::json!({
                "binding": binding,
                "tool": req.tool,
                "success": response.success,
            })
            .to_string(),
            now,
        );

        self.send_codex_dynamic_tool_reply(&rpc, &req.request_key, &response);
    }

    pub(super) fn handle_codex_event(&mut self, event: CodexEvent) {
        let now = unix_epoch_ms();
        match event {
            CodexEvent::TurnStarted {
                thread_id: native_tid,
                turn_id,
                ..
            } => {
                let Some(local_tid) = self.resolve_local_thread_id(&native_tid) else {
                    return;
                };
                if self
                    .cancelled_codex_turns
                    .get(&local_tid)
                    .is_some_and(|turns| turns.contains(&turn_id))
                {
                    return;
                }
                let has_unconfirmed_cancel = self
                    .codex_cancelled_unconfirmed_launches
                    .get(&local_tid)
                    .copied()
                    .unwrap_or(0)
                    > 0;
                if has_unconfirmed_cancel {
                    // R-018 race guard: while an aborted `turn/start` RPC reply is still in flight,
                    // ignore ambiguous `TurnStarted` notifications so an old cancelled turn cannot
                    // clobber a newly re-submitted turn's `turn_id` before `CodexTurnStarted` confirms it.
                    let matches_confirmed_active = self.active_turns.get(&local_tid).is_some_and(
                        |t| !t.turn_id.trim().is_empty() && t.turn_id == turn_id,
                    );
                    if !matches_confirmed_active {
                        return;
                    }
                }
                if let Some(active) = self.active_turns.get(&local_tid)
                    && !active.turn_id.trim().is_empty()
                    && active.turn_id != turn_id
                {
                    return;
                }
                self.codex_hosted_threads.insert(local_tid.clone());
                self.interrupting_turns.remove(&local_tid);
                self.record_child_turn_activity(&local_tid);
                let summary = "Codex 正在执行回合…".to_string();
                let (metrics, conn_gen) = if let Some(turn) = self.active_turns.get_mut(&local_tid) {
                    turn.turn_id = turn_id.clone();
                    turn.started_at = Instant::now();
                    turn.last_elapsed_secs = 0;
                    turn.last_action_summary = summary.clone();
                    turn.turn_metrics.elapsed_secs = Some(0);
                    turn.pending_file_previews.clear();
                    turn.confirmed_file_changes.clear();
                    (turn.turn_metrics.clone(), Some(turn.connection_generation))
                } else {
                    (
                        TurnMetrics {
                            elapsed_secs: Some(0),
                            ..TurnMetrics::empty()
                        },
                        self.codex_client.as_ref().map(CodexClient::connection_generation),
                    )
                };
                if !turn_id.trim().is_empty() {
                    let acceptance = NativeAcceptanceEvidence::Codex {
                        native_thread_id: native_tid.clone(),
                        turn_id: turn_id.clone(),
                        connection_generation: conn_gen,
                    };
                    self.complete_in_flight_watch_wake_delivered(&local_tid, &acceptance, now);
                }
                let state = ThreadRunState::Running {
                    action_summary: summary,
                };
                let _ = self
                    .db
                    .update_thread_state_and_metrics(&local_tid, &state, &metrics, now);
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "codex.turn.started",
                    &serde_json::json!({ "turn_id": turn_id }).to_string(),
                    now,
                );
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: local_tid,
                    state,
                    turn_metrics: metrics,
                });
            }
            CodexEvent::ItemStarted {
                thread_id: native_tid,
                item,
                ..
            } => {
                let Some(local_tid) = self.resolve_local_thread_id(&native_tid) else {
                    return;
                };
                self.codex_hosted_threads.insert(local_tid.clone());
                self.record_child_turn_activity(&local_tid);
                match &item {
                    CodexThreadItem::Other { item_type, .. }
                        if item_type == "contextCompaction" =>
                    {
                        self.compacting_threads.insert(local_tid.clone());
                    }
                    CodexThreadItem::CollabAgentToolCall { id, .. } => {
                        self.active_background_tasks
                            .entry(local_tid.clone())
                            .or_default()
                            .insert(id.clone());
                    }
                    _ => {}
                }
                if let CodexThreadItem::FileChange {
                    ref id,
                    ref changes,
                    ..
                } = item
                    && !changes.is_empty()
                    && let Some(turn) = self.active_turns.get_mut(&local_tid)
                {
                    let previews: Vec<UnifiedDiffFile> = changes
                        .iter()
                        .filter(|c| !c.path.trim().is_empty())
                        .map(|c| UnifiedDiffFile::from_unified_diff(c.path.clone(), &c.diff, false))
                        .collect();
                    turn.pending_file_previews.insert(id.clone(), previews);
                }
                if let Some(summary) = item.running_action_summary() {
                    self.update_running_action_summary(&local_tid, summary, now);
                }
                if let Some(t_item) = item.to_transcript_item(false, None)
                    && let Ok((seq_item, blob_meta)) =
                        self.db.upsert_transcript_item(&local_tid, &t_item, now)
                {
                    if let Some(meta) = blob_meta {
                        self.emit(CoreEvent::PayloadBlobStored { meta });
                    }
                    self.emit(CoreEvent::TranscriptItemUpserted {
                        thread_id: local_tid,
                        item: seq_item,
                    });
                }
            }
            CodexEvent::AgentMessageDelta {
                thread_id: native_tid,
                item_id,
                delta,
                ..
            } => {
                let Some(local_tid) = self.resolve_local_thread_id(&native_tid) else {
                    return;
                };
                if !delta.is_empty() {
                    self.record_child_turn_activity(&local_tid);
                }
                if let Some(turn) = self.active_turns.get_mut(&local_tid) {
                    if turn.first_output_at.is_none() && !delta.is_empty() {
                        turn.first_output_at = Some(Instant::now());
                    }
                    turn.in_flight_text
                        .entry(item_id.clone())
                        .or_default()
                        .push_str(&delta);
                }
                self.emit(CoreEvent::StreamTextDelta {
                    thread_id: local_tid,
                    item_id,
                    delta,
                });
            }
            CodexEvent::ReasoningSummaryTextDelta {
                thread_id: native_tid,
                item_id,
                delta,
                ..
            } => {
                let Some(local_tid) = self.resolve_local_thread_id(&native_tid) else {
                    return;
                };
                if !delta.is_empty() {
                    self.record_child_turn_activity(&local_tid);
                }
                let latest_summary = if let Some(turn) = self.active_turns.get_mut(&local_tid) {
                    let buf = turn.in_flight_reasoning.entry(item_id.clone()).or_default();
                    buf.push_str(&delta);
                    buf.lines()
                        .rev()
                        .find(|l| !l.trim().is_empty())
                        .map(|l| format!("思考：{}", l.trim()))
                } else {
                    (!delta.trim().is_empty()).then(|| format!("思考：{}", delta.trim()))
                };
                if let Some(summary) = latest_summary {
                    self.update_running_action_summary(&local_tid, summary, now);
                }
                self.emit(CoreEvent::ReasoningDelta {
                    thread_id: local_tid,
                    item_id,
                    delta,
                    is_summary: true,
                });
            }
            CodexEvent::ReasoningTextDelta {
                thread_id: native_tid,
                item_id,
                delta,
                ..
            } => {
                let Some(local_tid) = self.resolve_local_thread_id(&native_tid) else {
                    return;
                };
                if !delta.is_empty() {
                    self.record_child_turn_activity(&local_tid);
                }
                if let Some(turn) = self.active_turns.get_mut(&local_tid) {
                    if turn.first_output_at.is_none() && !delta.is_empty() {
                        turn.first_output_at = Some(Instant::now());
                    }
                    turn.in_flight_reasoning
                        .entry(item_id.clone())
                        .or_default()
                        .push_str(&delta);
                }
                self.emit(CoreEvent::ReasoningDelta {
                    thread_id: local_tid,
                    item_id,
                    delta,
                    is_summary: false,
                });
            }
            CodexEvent::CommandOutputDelta {
                thread_id: native_tid,
                item_id,
                delta,
                ..
            }
            | CodexEvent::FileChangeOutputDelta {
                thread_id: native_tid,
                item_id,
                delta,
                ..
            } => {
                let Some(local_tid) = self.resolve_local_thread_id(&native_tid) else {
                    return;
                };
                if !delta.is_empty() {
                    self.record_child_turn_activity(&local_tid);
                }
                if let Some(turn) = self.active_turns.get_mut(&local_tid) {
                    turn.in_flight_tool_output
                        .entry(item_id.clone())
                        .or_default()
                        .push_str(&delta);
                }
                self.emit(CoreEvent::ToolOutputDelta {
                    thread_id: local_tid,
                    item_id,
                    delta,
                });
            }
            CodexEvent::FileChangePatchUpdated {
                thread_id: native_tid,
                item_id,
                changes,
                ..
            } => {
                let Some(local_tid) = self.resolve_local_thread_id(&native_tid) else {
                    return;
                };
                self.record_child_turn_activity(&local_tid);
                // Patch updates before item completion are unconfirmed previews only: update the
                // in-progress tool card & approval preview cache, never the right-panel "改动" tab.
                let previews: Vec<UnifiedDiffFile> = changes
                    .iter()
                    .filter(|c| !c.path.trim().is_empty())
                    .map(|c| UnifiedDiffFile::from_unified_diff(c.path.clone(), &c.diff, false))
                    .collect();
                if let Some(turn) = self.active_turns.get_mut(&local_tid) {
                    turn.pending_file_previews
                        .insert(item_id.clone(), previews.clone());
                }
                if !previews.is_empty() {
                    let action_summary = match previews.as_slice() {
                        [single] => format!("编辑 {}", single.path),
                        [first, rest @ ..] => {
                            format!("编辑 {} 等 {} 个文件", first.path, rest.len() + 1)
                        }
                        [] => "应用文件改动…".to_string(),
                    };
                    self.update_running_action_summary(&local_tid, action_summary, now);
                    let summary = match previews.as_slice() {
                        [single] => format!("修改 {}", single.path),
                        [first, rest @ ..] => {
                            format!("修改 {} 等 {} 个文件", first.path, rest.len() + 1)
                        }
                        [] => "文件改动".to_string(),
                    };
                    let tool_item = TranscriptItem::tool_call(ToolCallRecord {
                        id: item_id,
                        category: ToolCategory::Edit,
                        tool_name: "edit".to_string(),
                        summary,
                        status: ToolStatus::Running,
                        line_count: None,
                        duration_ms: None,
                        payload: ToolPayload::Diff { files: previews },
                        expanded: false,
                    });
                    if let Ok((seq_item, blob_meta)) =
                        self.db.upsert_transcript_item(&local_tid, &tool_item, now)
                    {
                        if let Some(meta) = blob_meta {
                            self.emit(CoreEvent::PayloadBlobStored { meta });
                        }
                        self.emit(CoreEvent::TranscriptItemUpserted {
                            thread_id: local_tid,
                            item: seq_item,
                        });
                    }
                }
            }
            CodexEvent::ItemCompleted {
                thread_id: native_tid,
                item,
                ..
            } => {
                let Some(local_tid) = self.resolve_local_thread_id(&native_tid) else {
                    return;
                };
                self.record_child_turn_activity(&local_tid);
                match &item {
                    CodexThreadItem::Other { item_type, .. }
                        if item_type == "contextCompaction" =>
                    {
                        self.compacting_threads.remove(&local_tid);
                        self.on_long_session_compaction_finished(&local_tid, true, now);
                    }
                    CodexThreadItem::CollabAgentToolCall { id, .. } => {
                        if let Some(tasks) = self.active_background_tasks.get_mut(&local_tid) {
                            tasks.remove(id);
                            if tasks.is_empty() {
                                self.active_background_tasks.remove(&local_tid);
                            }
                        }
                    }
                    _ => {}
                }
                let item_id = item.id().to_string();
                let accumulated = self.active_turns.get_mut(&local_tid).and_then(|turn| {
                    turn.pending_file_previews.remove(&item_id);
                    turn.in_flight_text
                        .remove(&item_id)
                        .or_else(|| turn.in_flight_reasoning.remove(&item_id))
                        .or_else(|| turn.in_flight_tool_output.remove(&item_id))
                });
                let confirmed_from_item: Option<Vec<UnifiedDiffFile>> = match &item {
                    CodexThreadItem::FileChange {
                        status, changes, ..
                    } if *status == ToolStatus::Succeeded || *status == ToolStatus::Running => {
                        let parsed: Vec<UnifiedDiffFile> = changes
                            .iter()
                            .filter(|c| !c.path.trim().is_empty())
                            .map(|c| {
                                UnifiedDiffFile::from_unified_diff(c.path.clone(), &c.diff, true)
                            })
                            .collect();
                        (!parsed.is_empty()).then_some(parsed)
                    }
                    _ => None,
                };
                if let Some(t_item) = item.to_transcript_item(true, accumulated.as_deref())
                    && let Ok((seq_item, blob_meta)) =
                        self.db.upsert_transcript_item(&local_tid, &t_item, now)
                {
                    let _ = self.db.append_journal_event(
                        Some(&local_tid),
                        "codex.item.completed",
                        &serde_json::json!({
                            "item_id": seq_item.item.id(),
                            "item_seq": seq_item.item_seq,
                        })
                        .to_string(),
                        now,
                    );
                    if let Some(meta) = blob_meta {
                        self.emit(CoreEvent::PayloadBlobStored { meta });
                    }
                    self.emit(CoreEvent::TranscriptItemUpserted {
                        thread_id: local_tid.clone(),
                        item: seq_item,
                    });
                }
                if let Some(confirmed_files) = confirmed_from_item {
                    let (merged, changed) = if let Some(turn) = self.active_turns.get_mut(&local_tid)
                    {
                        let next = merge_confirmed_diff_files(
                            &turn.confirmed_file_changes,
                            &confirmed_files,
                        );
                        let diff_changed = turn.confirmed_file_changes != next;
                        turn.confirmed_file_changes = next.clone();
                        (next, diff_changed)
                    } else {
                        let existing = self
                            .db
                            .load_thread_turn_changes(&local_tid)
                            .unwrap_or_default();
                        let next = merge_confirmed_diff_files(&existing, &confirmed_files);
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
            CodexEvent::TokenUsageUpdated {
                thread_id: native_tid,
                context_used_tokens,
                total_tokens,
                context_window_tokens,
                total_input_tokens,
                total_cached_input_tokens,
                total_output_tokens,
                total_reasoning_output_tokens,
                last_input_tokens,
                last_cached_input_tokens,
                last_output_tokens,
                ..
            } => {
                let Some(local_tid) = self.resolve_local_thread_id(&native_tid) else {
                    return;
                };
                let (metrics, turn_model, turn_ttft_ms, turn_stream_ms) =
                    if let Some(turn) = self.active_turns.get_mut(&local_tid) {
                        if let Some(used) = context_used_tokens {
                            turn.turn_metrics.context_used_tokens = Some(used);
                        }
                        // C-06: always overwrite window so a missing `modelContextWindow` clears
                        // any stale window from a previous model rather than miscalculating %.
                        turn.turn_metrics.context_window_tokens = context_window_tokens;
                        let ttft = turn.first_output_at.map(|t| {
                            t.saturating_duration_since(turn.started_at).as_millis() as u64
                        });
                        let stream = turn.first_output_at.map(|t| {
                            Instant::now().saturating_duration_since(t).as_millis() as u64
                        });
                        (
                            turn.turn_metrics.clone(),
                            turn.model_id.clone(),
                            ttft,
                            stream,
                        )
                    } else {
                        let mut existing = self
                            .db
                            .get_thread_metadata(&local_tid, now)
                            .ok()
                            .flatten()
                            .map(|t| t.turn_metrics)
                            .unwrap_or_else(TurnMetrics::empty);
                        if let Some(used) = context_used_tokens {
                            existing.context_used_tokens = Some(used);
                        }
                        existing.context_window_tokens = context_window_tokens;
                        (existing, None, None, None)
                    };
                let _ = self.db.update_thread_turn_metrics(&local_tid, &metrics, now);
                self.emit(CoreEvent::TurnMetricsUpdated {
                    thread_id: local_tid.clone(),
                    turn_metrics: metrics.clone(),
                });

                let mut snap = self
                    .db
                    .load_thread_usage_metrics(&local_tid)
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                let prev_totals = self
                    .codex_last_billed_totals
                    .get(&local_tid)
                    .copied()
                    .unwrap_or_else(|| CodexBilledTotals {
                        input_tokens: snap.input_tokens.unwrap_or(0),
                        cached_input_tokens: snap.cached_read_tokens.unwrap_or(0),
                        output_tokens: snap.output_tokens.unwrap_or(0),
                    });
                let model_id = turn_model.or_else(|| {
                    self.db
                        .get_thread_metadata(&local_tid, now)
                        .ok()
                        .flatten()
                        .and_then(|t| t.model_id)
                });
                snap.context_used_tokens = metrics.context_used_tokens;
                snap.context_window_tokens = metrics.context_window_tokens;
                snap.recompute_context_permille();
                if let Some(inp) = total_input_tokens {
                    snap.input_tokens = Some(inp);
                    if let Some(cached) = total_cached_input_tokens {
                        snap.cached_read_tokens = Some(cached);
                        snap.uncached_input_tokens = Some(inp.saturating_sub(cached));
                        snap.session_cache_hit_permille =
                            crate::model::SessionUsageSnapshot::ratio_permille(cached, inp);
                    }
                }
                if let (Some(li), Some(lc)) = (last_input_tokens, last_cached_input_tokens) {
                    snap.latest_cache_hit_permille =
                        crate::model::SessionUsageSnapshot::ratio_permille(lc, li);
                }
                if let Some(out) = total_output_tokens {
                    snap.output_tokens = Some(out);
                }
                if let Some(reason) = total_reasoning_output_tokens {
                    snap.reasoning_output_tokens = Some(reason);
                }
                if let Some(tot) = total_tokens {
                    snap.total_tokens = Some(tot);
                } else if let (Some(i), Some(o)) = (snap.input_tokens, snap.output_tokens) {
                    snap.total_tokens = Some(i.saturating_add(o));
                }
                if let Some(ttft) = turn_ttft_ms {
                    snap.ttft_ms = Some(ttft);
                }
                if let (Some(out), Some(dur)) = (last_output_tokens, turn_stream_ms)
                    && let Some(speed) = crate::model::SessionUsageSnapshot::speed_x10(out, dur)
                {
                    snap.output_tokens_per_sec_x10 = Some(speed);
                }
                if let Some(ref mid) = model_id {
                    snap.last_model_id = Some(mid.clone());
                }

                // P1-6: Bill strictly on incremental token deltas using the active model so
                // switching models mid-session never reprices earlier historical tokens.
                if let (Some(cur_in), Some(cur_out)) = (total_input_tokens, total_output_tokens) {
                    let cur_cached = total_cached_input_tokens.unwrap_or(0);
                    let (delta_in, delta_cached, delta_out) =
                        if cur_in >= prev_totals.input_tokens && cur_out >= prev_totals.output_tokens
                        {
                            let d_in = cur_in - prev_totals.input_tokens;
                            let d_out = cur_out - prev_totals.output_tokens;
                            let d_cached = cur_cached
                                .saturating_sub(prev_totals.cached_input_tokens)
                                .min(d_in);
                            (d_in, d_cached, d_out)
                        } else {
                            let d_in = last_input_tokens.unwrap_or(cur_in);
                            let d_out = last_output_tokens.unwrap_or(cur_out);
                            let d_cached = last_cached_input_tokens
                                .unwrap_or(cur_cached)
                                .min(d_in);
                            (d_in, d_cached, d_out)
                        };
                    self.codex_last_billed_totals.insert(
                        local_tid.clone(),
                        CodexBilledTotals {
                            input_tokens: cur_in,
                            cached_input_tokens: cur_cached,
                            output_tokens: cur_out,
                        },
                    );
                    if delta_in > 0 || delta_out > 0 {
                        snap.request_count = snap.request_count.saturating_add(1);
                        let delta_cost = self.price_catalog.estimate_requests(&[PricedUsageRequest {
                            model: model_id.clone(),
                            provider: Some("openai".to_string()),
                            input_tokens: delta_in,
                            cached_read_tokens: total_cached_input_tokens.map(|_| delta_cached),
                            cached_write_tokens: Some(0),
                            output_tokens: delta_out,
                        }]);
                        if let Some(add_total) = delta_cost.total_cost_micros {
                            snap.estimated_cost_micros = Some(
                                snap.estimated_cost_micros
                                    .unwrap_or(0)
                                    .saturating_add(add_total),
                            );
                            snap.input_cost_micros = Some(
                                snap.input_cost_micros
                                    .unwrap_or(0)
                                    .saturating_add(delta_cost.input_cost_micros.unwrap_or(0)),
                            );
                            snap.cache_read_cost_micros = Some(
                                snap.cache_read_cost_micros
                                    .unwrap_or(0)
                                    .saturating_add(delta_cost.cache_read_cost_micros.unwrap_or(0)),
                            );
                            snap.cache_write_cost_micros = Some(
                                snap.cache_write_cost_micros
                                    .unwrap_or(0)
                                    .saturating_add(delta_cost.cache_write_cost_micros.unwrap_or(0)),
                            );
                            snap.output_cost_micros = Some(
                                snap.output_cost_micros
                                    .unwrap_or(0)
                                    .saturating_add(delta_cost.output_cost_micros.unwrap_or(0)),
                            );
                            snap.cost_source = Some(crate::model::CostSource::PublicPrice);
                            snap.pricing_table_source = Some(delta_cost.table_source);
                        }
                        for unpriced in delta_cost.unpriced_models {
                            if !snap.unpriced_models.contains(&unpriced) {
                                snap.unpriced_models.push(unpriced);
                            }
                        }
                    }
                }
                snap.data_source = Some("Codex tokenUsage".to_string());
                if !snap.is_empty() {
                    let usage_permille = snap.context_usage_permille;
                    let _ = self.db.update_thread_usage_metrics(&local_tid, &snap);
                    self.emit(CoreEvent::ThreadUsageUpdated {
                        thread_id: local_tid.clone(),
                        usage: snap,
                    });
                    self.on_long_session_usage_updated(&local_tid, usage_permille, now);
                }
            }
            CodexEvent::ThreadStatusChanged {
                thread_id: native_tid,
                status,
            } => {
                let Some(local_tid) = self.resolve_local_thread_id(&native_tid) else {
                    return;
                };
                if self.active_turns.contains_key(&local_tid) {
                    self.record_child_turn_activity(&local_tid);
                }
                let next_state = match status {
                    CodexThreadStatus::Active {
                        waiting_on_approval: true,
                        ..
                    }
                    | CodexThreadStatus::Active {
                        waiting_on_user_input: true,
                        ..
                    } => Some(ThreadRunState::NeedsAttention),
                    CodexThreadStatus::Active { .. } => {
                        if let Some(turn) = self.active_turns.get(&local_tid) {
                            let waiting_in_db = self
                                .db
                                .get_thread_metadata(&local_tid, now)
                                .ok()
                                .flatten()
                                .is_some_and(|m| {
                                    m.state == ThreadRunState::NeedsAttention
                                        && !m.has_pending_interactions()
                                });
                            waiting_in_db.then(|| ThreadRunState::Running {
                                action_summary: turn.last_action_summary.clone(),
                            })
                        } else {
                            Some(ThreadRunState::Running {
                                action_summary: "Codex 运行中…".to_string(),
                            })
                        }
                    }
                    CodexThreadStatus::SystemError => Some(ThreadRunState::Idle),
                    CodexThreadStatus::Idle | CodexThreadStatus::NotLoaded => None,
                };
                if let Some(state) = next_state {
                    let metrics = self
                        .active_turns
                        .get(&local_tid)
                        .map(|t| t.turn_metrics.clone())
                        .or_else(|| {
                            self.db
                                .get_thread_metadata(&local_tid, now)
                                .ok()
                                .flatten()
                                .map(|t| t.turn_metrics)
                        })
                        .unwrap_or_else(TurnMetrics::empty);
                    let _ = self
                        .db
                        .update_thread_state_and_metrics(&local_tid, &state, &metrics, now);
                    self.emit(CoreEvent::ThreadStateUpdated {
                        thread_id: local_tid,
                        state,
                        turn_metrics: metrics,
                    });
                }
            }
            CodexEvent::TurnCompleted {
                thread_id: native_tid,
                turn_id,
                status,
                duration_ms,
                error_message,
            } => {
                let Some(local_tid) = self.resolve_local_thread_id(&native_tid) else {
                    return;
                };
                let is_cancelled_turn = self
                    .cancelled_codex_turns
                    .get(&local_tid)
                    .is_some_and(|turns| turns.contains(&turn_id));
                if let Some(active) = self.active_turns.get(&local_tid) {
                    let mismatched_turn = !active.turn_id.trim().is_empty()
                        && !turn_id.trim().is_empty()
                        && active.turn_id != turn_id;
                    if is_cancelled_turn || mismatched_turn {
                        // Stale completion from a previously stopped turn must never clobber a
                        // newer active turn on the same thread (`R-018`).
                        return;
                    }
                }
                let finished_turn = self.active_turns.remove(&local_tid);
                if finished_turn.is_some() {
                    let _ = self.pending_turn_launches.cancel(&local_tid);
                }
                self.clear_child_turn_activity(&local_tid);
                let finished_conn_gen = finished_turn.as_ref().map(|t| t.connection_generation);
                if !turn_id.trim().is_empty() {
                    let acceptance = NativeAcceptanceEvidence::Codex {
                        native_thread_id: native_tid.clone(),
                        turn_id: turn_id.clone(),
                        connection_generation: finished_conn_gen,
                    };
                    self.complete_in_flight_watch_wake_delivered(&local_tid, &acceptance, now);
                }
                self.compacting_threads.remove(&local_tid);
                self.interrupting_turns.remove(&local_tid);
                self.active_background_tasks.remove(&local_tid);
                if !turn_id.trim().is_empty() {
                    self.last_completed_turn_ids
                        .insert(local_tid.clone(), turn_id.clone());
                }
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
                if let Some(ms) = duration_ms {
                    metrics.elapsed_secs = Some(ms.div_ceil(1000));
                } else if let Some(ref turn) = finished_turn {
                    metrics.elapsed_secs = Some(turn.started_at.elapsed().as_secs());
                }

                let mut turn_usage_permille: Option<u16> = None;
                if let Some(ref turn) = finished_turn {
                    let total_ms = duration_ms
                        .unwrap_or_else(|| turn.started_at.elapsed().as_millis() as u64);
                    let ttft_ms = turn.first_output_at.map(|t| {
                        t.saturating_duration_since(turn.started_at).as_millis() as u64
                    });
                    let mut snap = self
                        .db
                        .load_thread_usage_metrics(&local_tid)
                        .ok()
                        .flatten()
                        .unwrap_or_default();
                    snap.turn_duration_ms = Some(total_ms);
                    if let Some(ttft) = ttft_ms {
                        snap.ttft_ms = Some(ttft);
                    }
                    if metrics.context_used_tokens.is_some() {
                        snap.context_used_tokens = metrics.context_used_tokens;
                    }
                    snap.context_window_tokens = metrics.context_window_tokens;
                    snap.recompute_context_permille();
                    turn_usage_permille = snap.context_usage_permille;
                    if snap.data_source.is_none() {
                        snap.data_source = Some("Codex".to_string());
                    }
                    let _ = self.db.update_thread_usage_metrics(&local_tid, &snap);
                    self.emit(CoreEvent::ThreadUsageUpdated {
                        thread_id: local_tid.clone(),
                        usage: snap,
                    });
                }

                // Flush any partial streamed assistant messages not yet closed by item/completed.
                if let Some(turn) = finished_turn {
                    for (item_id, partial_text) in turn.in_flight_text {
                        if partial_text.is_empty() {
                            continue;
                        }
                        let ts = crate::store::format_transcript_timestamp_label(now, now);
                        let finalized =
                            TranscriptItem::assistant(item_id, partial_text, ts, false);
                        if let Ok((seq_item, _)) =
                            self.db.upsert_transcript_item(&local_tid, &finalized, now)
                        {
                            self.emit(CoreEvent::TranscriptItemUpserted {
                                thread_id: local_tid.clone(),
                                item: seq_item,
                            });
                        }
                    }
                }

                // R-008: on Failed/Interrupted turns, settle any lingering ToolStatus::Running cards
                // and clear pending ServerRequests bound to this terminated turn_id.
                if matches!(
                    status,
                    CodexTurnStatus::Failed | CodexTurnStatus::Interrupted
                ) {
                    self.settle_running_tools_for_thread(&local_tid, now);
                    let turn_pending_ids: Vec<(String, String)> = self
                        .pending_server_requests
                        .iter()
                        .filter(|(_, p)| {
                            p.local_thread_id == local_tid
                                && p.request.turn_id() == Some(turn_id.as_str())
                        })
                        .map(|(iid, p)| (iid.clone(), p.request_key.clone()))
                        .collect();
                    let settle_reason = if status == CodexTurnStatus::Interrupted {
                        "已随回合取消结清"
                    } else {
                        "已随回合失败结清"
                    };
                    for (interaction_id, request_key) in turn_pending_ids {
                        self.pending_server_requests.remove(&interaction_id);
                        if let Some(ref client) = self.codex_client {
                            client.cancel_pending_server_request(&request_key);
                        }
                        if let Ok(Some((updated_thread, resolution))) = self.db.resolve_interaction(
                            &local_tid,
                            &interaction_id,
                            InteractionResolveAction::Settle {
                                reason: settle_reason.to_string(),
                            },
                            now,
                        ) {
                            self.emit(CoreEvent::InteractionResolved {
                                updated_thread,
                                interaction_id,
                                resolution,
                            });
                        }
                    }
                }

                // R-008: preserve NeedsAttention if any unresolved pending interactions remain.
                let has_pending_interactions = self
                    .db
                    .get_thread_metadata(&local_tid, now)
                    .ok()
                    .flatten()
                    .is_some_and(|meta| meta.has_pending_interactions());
                let final_state = if has_pending_interactions {
                    ThreadRunState::NeedsAttention
                } else {
                    match status {
                        CodexTurnStatus::Completed => ThreadRunState::Completed,
                        CodexTurnStatus::Interrupted | CodexTurnStatus::Failed => {
                            ThreadRunState::Idle
                        }
                        CodexTurnStatus::InProgress => ThreadRunState::Idle,
                    }
                };
                let _ = self.db.update_thread_state_and_metrics(
                    &local_tid,
                    &final_state,
                    &metrics,
                    now,
                );
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "codex.turn.completed",
                    &serde_json::json!({
                        "turn_id": turn_id,
                        "status": format!("{status:?}"),
                        "duration_ms": duration_ms,
                    })
                    .to_string(),
                    now,
                );
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: local_tid.clone(),
                    state: final_state,
                    turn_metrics: metrics,
                });

                if status == CodexTurnStatus::Failed {
                    let msg = error_message.unwrap_or_else(|| "回合执行失败".to_string());
                    if !has_pending_interactions {
                        self.record_delegation_terminal_for_child(
                            &local_tid,
                            DelegationPhase::Failed,
                            Some(&msg),
                            now,
                        );
                        self.on_target_thread_terminal(
                            &local_tid,
                            WatchTerminalOutcome::Failed,
                            Some(&msg),
                            now,
                        );
                    }
                    self.persist_and_emit_notice(
                        &local_tid,
                        "codex-turn-failed",
                        format!("Codex 回合失败：{msg}"),
                        now,
                    );
                } else if !has_pending_interactions {
                    match status {
                        CodexTurnStatus::Completed => {
                            if !turn_id.trim().is_empty() {
                                self.record_delegation_accepted_for_child(
                                    &local_tid,
                                    NativeAcceptanceEvidence::Codex {
                                        native_thread_id: native_tid.clone(),
                                        turn_id: turn_id.clone(),
                                        connection_generation: finished_conn_gen,
                                    },
                                    now,
                                );
                            }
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
                        CodexTurnStatus::Interrupted => {
                            self.record_delegation_terminal_for_child(
                                &local_tid,
                                DelegationPhase::Cancelled,
                                Some("Codex 回合已中断"),
                                now,
                            );
                            self.on_target_thread_terminal(
                                &local_tid,
                                WatchTerminalOutcome::Cancelled,
                                Some("Codex 回合已中断"),
                                now,
                            );
                        }
                        CodexTurnStatus::Failed | CodexTurnStatus::InProgress => {}
                    }
                }
                if status != CodexTurnStatus::Completed {
                    let _ = self.shared.remove_deferred_codex_prompts(&local_tid);
                }
                self.on_long_session_compaction_finished(
                    &local_tid,
                    status == CodexTurnStatus::Completed,
                    now,
                );
                if !has_pending_interactions {
                    if status == CodexTurnStatus::Completed
                        && let Some(deferred) = self.shared.pop_deferred_codex_prompt(&local_tid)
                    {
                        let fresh_thread = self
                            .db
                            .get_thread_metadata(&local_tid, now)
                            .ok()
                            .flatten()
                            .unwrap_or(deferred.thread);
                        self.dispatch_codex_prompt(
                            &fresh_thread,
                            &deferred.content,
                            deferred.images,
                            deferred.model_id,
                            deferred.thinking_level,
                            deferred.submitted_at,
                        );
                    } else {
                        self.on_long_session_usage_updated(&local_tid, turn_usage_permille, now);
                        self.drain_pending_watches_for_parent(&local_tid, now);
                        self.drain_thread_mailbox_on_idle(&local_tid, now);
                    }
                }
                self.sample_and_emit_memory();
            }
            CodexEvent::Error {
                thread_id: native_tid,
                message,
                will_retry,
                codex_error_info,
                ..
            } => {
                let is_usage_limit = is_codex_usage_limit_exceeded(codex_error_info.as_deref());
                let display_message = if is_usage_limit {
                    let reset_hint = self
                        .shared
                        .current_codex_rate_limits()
                        .and_then(|snap| {
                            snap.primary
                                .as_ref()
                                .and_then(|w| w.resets_at)
                                .or_else(|| snap.secondary.as_ref().and_then(|w| w.resets_at))
                        })
                        .map(|ts| format!("（预计重置时间戳：{ts}）"))
                        .unwrap_or_default();
                    format!("Codex 额度已达上限：{message}{reset_hint}")
                } else {
                    message.clone()
                };
                if let Some(local_tid) = self.resolve_local_thread_id(&native_tid) {
                    let _ = self.db.append_journal_event(
                        Some(&local_tid),
                        "codex.error",
                        &serde_json::json!({
                            "message": message,
                            "will_retry": will_retry,
                            "codex_error_info": codex_error_info,
                            "usage_limit_exceeded": is_usage_limit,
                        })
                        .to_string(),
                        now,
                    );
                    if !will_retry {
                        let notice_text = if is_usage_limit {
                            display_message.clone()
                        } else {
                            format!("Codex 错误：{message}")
                        };
                        self.persist_and_emit_notice(
                            &local_tid,
                            if is_usage_limit {
                                "codex-usage-limit"
                            } else {
                                "codex-error"
                            },
                            notice_text,
                            now,
                        );
                    }
                }
                if !will_retry {
                    self.emit(CoreEvent::Error {
                        operation: if is_usage_limit {
                            "CodexUsageLimit".into()
                        } else {
                            "CodexTurn".into()
                        },
                        message: display_message,
                    });
                }
            }
            CodexEvent::RateLimitsUpdated(update) => {
                let snapshot = self.shared.apply_codex_rate_limits_update(&update);
                self.emit(CoreEvent::CodexRateLimitsUpdated(Some(snapshot)));
            }
            CodexEvent::AccountUpdated => {
                self.shared.clear_codex_rate_limits();
                self.emit(CoreEvent::CodexRateLimitsUpdated(None));
            }
            CodexEvent::Warning {
                thread_id: native_tid,
                message,
            } => {
                if is_codex_config_warning(&message) {
                    self.emit(CoreEvent::CodexConfigWarning { message });
                } else if let Some(ref ntid) = native_tid
                    && let Some(local_tid) = self.resolve_local_thread_id(ntid)
                {
                    self.persist_and_emit_notice(
                        &local_tid,
                        "codex-warn",
                        format!("Codex 警告：{message}"),
                        now,
                    );
                }
            }
            CodexEvent::ServerRequestReceived(req) => {
                let Some(local_tid) = self.resolve_local_thread_id(&req.thread_id) else {
                    if let Some(ref client) = self.codex_client {
                        let _ = client.reply_server_request(
                            &req.request_key,
                            req.build_cancel_response("未找到对应的本地会话"),
                        );
                    }
                    return;
                };
                self.record_child_turn_activity(&local_tid);
                if let CodexServerRequestKind::CommandExecutionApproval {
                    command: Some(cmd),
                    cwd,
                    ..
                } = &req.kind
                {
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
                    if let Some(reason) =
                        crate::delegation::detect_forbidden_git_worktree_add_command(
                            &self.db,
                            cmd,
                            cwd.as_deref(),
                            thread_cwd.as_deref(),
                        )
                    {
                        if let Some(ref client) = self.codex_client {
                            let reply = req.build_response(&InteractionResolution::Rejected {
                                note: Some(reason.clone()),
                            });
                            let _ = client.reply_server_request(&req.request_key, reply);
                        }
                        let _ = self.db.append_journal_event(
                            Some(&local_tid),
                            "worktree.policy.blocked",
                            &serde_json::json!({
                                "harness": "codex",
                                "command": cmd,
                                "cwd": cwd,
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
                }
                let fallback_previews = req
                    .item_id()
                    .and_then(|iid| {
                        self.active_turns
                            .get(&local_tid)
                            .and_then(|t| t.pending_file_previews.get(iid))
                            .cloned()
                    })
                    .unwrap_or_default();
                let interaction_id = self.next_notice_id("srvreq");
                let (card, pending_ref) =
                    req.to_interaction_card(interaction_id.clone(), fallback_previews);
                let transcript_item =
                    TranscriptItem::interaction(format!("item-{interaction_id}"), card);
                match self.db.record_pending_interaction(
                    &local_tid,
                    &transcript_item,
                    pending_ref,
                    now,
                ) {
                    Ok(Some((updated_thread, seq_item))) => {
                        self.pending_server_requests.insert(
                            interaction_id,
                            PendingCodexServerRequest {
                                request_key: req.request_key.clone(),
                                local_thread_id: local_tid,
                                request: *req,
                            },
                        );
                        self.emit(CoreEvent::InteractionRequested {
                            updated_thread,
                            item: seq_item,
                        });
                    }
                    Ok(None) => {
                        if let Some(ref client) = self.codex_client {
                            let _ = client.reply_server_request(
                                &req.request_key,
                                req.build_cancel_response("目标会话不存在"),
                            );
                        }
                    }
                    Err(err) => {
                        if let Some(ref client) = self.codex_client {
                            let _ = client.reply_server_request(
                                &req.request_key,
                                req.build_cancel_response("持久化交互卡失败"),
                            );
                        }
                        self.emit(CoreEvent::Error {
                            operation: "ServerRequestReceived".into(),
                            message: err.to_string(),
                        });
                    }
                }
            }
            CodexEvent::DynamicToolCallRequested(req) => {
                self.handle_codex_dynamic_tool_call(*req, now);
            }
            CodexEvent::ServerRequestResolved {
                thread_id: native_tid,
                request_key,
                ..
            } => {
                if let Some(ref client) = self.codex_client {
                    client.cancel_pending_server_request(&request_key);
                }
                let matched_id = self
                    .pending_server_requests
                    .iter()
                    .find(|(_, p)| p.request_key == request_key)
                    .map(|(iid, _)| iid.clone());
                if let Some(interaction_id) = matched_id
                    && let Some(pending) = self.pending_server_requests.remove(&interaction_id)
                {
                    if self.active_turns.contains_key(&pending.local_thread_id) {
                        self.record_child_turn_activity(&pending.local_thread_id);
                    }
                    if let Ok(Some((updated_thread, resolution))) = self.db.resolve_interaction(
                        &pending.local_thread_id,
                        &interaction_id,
                        InteractionResolveAction::Settle {
                            reason: "服务端已结清该请求".to_string(),
                        },
                        now,
                    ) {
                        self.emit(CoreEvent::InteractionResolved {
                            updated_thread,
                            interaction_id,
                            resolution,
                        });
                    }
                } else if let Some(_local_tid) = self.resolve_local_thread_id(&native_tid) {
                    // Already resolved locally; idempotent no-op.
                }
            }
            CodexEvent::ServerRequestRejected {
                thread_id,
                method,
                reason,
                ..
            } => {
                let notice_text =
                    format!("暂未支持的服务端请求 `{method}`（已返回 -32601）：{reason}");
                let mut target_threads: Vec<String> = Vec::new();
                if let Some(ref ntid) = thread_id
                    && let Some(local_tid) = self.resolve_local_thread_id(ntid)
                {
                    target_threads.push(local_tid);
                }
                if target_threads.is_empty() {
                    target_threads = self.active_turns.keys().cloned().collect();
                }
                for local_tid in &target_threads {
                    self.persist_and_emit_notice(
                        local_tid,
                        "codex-srvreq-unsupported",
                        notice_text.clone(),
                        now,
                    );
                }
                if target_threads.is_empty() {
                    self.emit(CoreEvent::Error {
                        operation: format!("ServerRequest({method})"),
                        message: notice_text,
                    });
                }
            }
            CodexEvent::TurnDiffUpdated {
                thread_id: native_tid,
                diff,
                ..
            } => {
                let Some(local_tid) = self.resolve_local_thread_id(&native_tid) else {
                    return;
                };
                if self.active_turns.contains_key(&local_tid) {
                    self.record_child_turn_activity(&local_tid);
                }
                let parsed = UnifiedDiffFile::parse_multi_file_unified_diff(&diff, true);
                let is_explicit_clear = diff.trim().is_empty();
                if parsed.is_empty() && !is_explicit_clear {
                    // Never project diffs whose paths/hunks cannot be confirmed from the event.
                    return;
                }
                let changed = if let Some(turn) = self.active_turns.get_mut(&local_tid) {
                    let diff_changed = turn.confirmed_file_changes != parsed;
                    turn.confirmed_file_changes = parsed.clone();
                    diff_changed
                } else {
                    let existing = self
                        .db
                        .load_thread_turn_changes(&local_tid)
                        .unwrap_or_default();
                    existing != parsed
                };
                // R-009: strictly ignore duplicate identical turn/diff/updated payloads so
                // SQLite `has_unread_changes` is not re-set after the user already viewed it.
                if changed {
                    let _ = self.db.update_thread_turn_changes(
                        &local_tid,
                        &parsed,
                        Some(!parsed.is_empty()),
                        now,
                    );
                    let _ = self.db.append_journal_event(
                        Some(&local_tid),
                        "codex.turn.diff_updated",
                        &serde_json::json!({ "file_count": parsed.len() }).to_string(),
                        now,
                    );
                    self.emit(CoreEvent::TurnChangesUpdated {
                        thread_id: local_tid,
                        changes: parsed,
                    });
                }
            }
            CodexEvent::TransportClosed {
                reason,
                recent_stderr,
            } => {
                self.handle_codex_disconnect(reason, recent_stderr, now);
            }
        }
    }
}
