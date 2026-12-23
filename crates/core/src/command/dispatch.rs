//! UI command dispatch, prompt enqueueing, interaction resolution, and notice persistence.

use super::*;
use crate::harness::agy::AgyModeEntry;

/// Synthetic key caching the latest probed agy catalog (`configOptions`, `availableModels`,
/// `supports_image_prompt`) for new-session drafts before any live agy thread exists.
const AGY_CATALOG_PROBE_KEY: &str = "__agy-catalog-probe__";

/// Sends a background worker result without ever deadlocking on shutdown when the bounded
/// `async_result_tx` channel is full (`WO-006`).
fn send_async_result_cancellable(
    tx: &Sender<WorkerAsyncResult>,
    cancel: &AtomicBool,
    mut msg: WorkerAsyncResult,
) -> bool {
    loop {
        if cancel.load(Ordering::Acquire) {
            return false;
        }
        match tx.send_timeout(msg, Duration::from_millis(50)) {
            Ok(()) => return true,
            Err(flume::SendTimeoutError::Timeout(returned)) => {
                msg = returned;
            }
            Err(flume::SendTimeoutError::Disconnected(_)) => return false,
        }
    }
}

impl CoreWorker {
    pub(super) fn enqueue_and_dispatch_prompt(
        &mut self,
        submitted_thread: ThreadSummary,
        harness_prompt: String,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        now: i64,
    ) {
        self.enqueue_and_dispatch_prompt_with_images(
            submitted_thread,
            harness_prompt,
            Vec::new(),
            model_id,
            thinking_level,
            now,
        );
    }

    pub(super) fn enqueue_and_dispatch_prompt_with_images(
        &mut self,
        submitted_thread: ThreadSummary,
        harness_prompt: String,
        images: Vec<ImageAttachment>,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        now: i64,
    ) {
        let effective_harness = submitted_thread.harness;
        // WO-125 / WO-126: inject the one-shot post-compaction workspace fact snapshot or
        // seamless relay handover brief into the next outgoing prompt (never into `/compact`
        // itself), consuming it immediately on use.
        let harness_prompt = if !Self::is_compact_slash_prompt(&harness_prompt)
            && self.has_harness_factory(effective_harness)
            && let Some(snapshot) = self.take_pending_fact_snapshot_for_dispatch(
                &submitted_thread.id,
                self.is_long_session_enabled_for_thread(&submitted_thread.id),
            )
        {
            if harness_prompt.trim().is_empty() {
                snapshot
            } else {
                format!("{snapshot}\n\n{harness_prompt}")
            }
        } else {
            harness_prompt
        };
        let effective_model_id = model_id
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
            .or_else(|| submitted_thread.model_id.clone());
        let effective_thinking_level = thinking_level.or(submitted_thread.thinking_level);
        if effective_harness == HarnessKind::Codex && self.codex_factory.is_some() {
            let queued_prompt = QueuedCodexPrompt {
                thread: submitted_thread.clone(),
                content: harness_prompt,
                images,
                model_id: effective_model_id,
                thinking_level: effective_thinking_level,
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
                        action_summary: "等待空闲进程回收完成，即将恢复会话…".to_string(),
                    };
                    let metrics = submitted_thread.turn_metrics.clone();
                    let _ = self.db.update_thread_state_and_metrics(
                        &submitted_thread.id,
                        &waiting_state,
                        &metrics,
                        now,
                    );
                    self.emit(CoreEvent::ThreadStateUpdated {
                        thread_id: submitted_thread.id,
                        state: waiting_state,
                        turn_metrics: metrics,
                    });
                    self.emit_reclaim_report(
                        ReclaimPhase::Reclaiming,
                        Vec::new(),
                        format!(
                            "回收中已暂存 {queue_len} 条消息，待旧进程归零后恢复并发送…"
                        ),
                    );
                }
            }
        } else if effective_harness == HarnessKind::Pi && self.pi_factory.is_some() {
            let queued_prompt = QueuedPiPrompt {
                thread: submitted_thread.clone(),
                content: harness_prompt,
                images,
                model_id: effective_model_id,
                thinking_level: effective_thinking_level,
                submitted_at: Instant::now(),
            };
            let enqueue_action = self
                .pi_lifecycles
                .entry(submitted_thread.id.clone())
                .or_default()
                .enqueue_prompt(queued_prompt);
            match enqueue_action {
                PromptEnqueueAction::DispatchNow(prompt) => {
                    self.dispatch_pi_prompt(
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
                        action_summary: "等待 Pi 空闲进程回收完成，即将恢复原会话…".to_string(),
                    };
                    let metrics = submitted_thread.turn_metrics.clone();
                    let _ = self.db.update_thread_state_and_metrics(
                        &submitted_thread.id,
                        &waiting_state,
                        &metrics,
                        now,
                    );
                    self.emit(CoreEvent::ThreadStateUpdated {
                        thread_id: submitted_thread.id.clone(),
                        state: waiting_state,
                        turn_metrics: metrics,
                    });
                    self.emit_pi_reclaim_report(
                        Some(&submitted_thread.id),
                        ReclaimPhase::Reclaiming,
                        Vec::new(),
                        format!(
                            "Pi 回收中已暂存 {queue_len} 条消息，待旧进程归零后恢复原会话并发送…"
                        ),
                        false,
                    );
                }
            }
        } else if effective_harness == HarnessKind::Agy && self.agy_factory.is_some() {
            let queued_prompt = QueuedAgyPrompt {
                thread: submitted_thread.clone(),
                content: harness_prompt,
                images,
                model_id: effective_model_id,
                thinking_level: effective_thinking_level,
                submitted_at: Instant::now(),
            };
            let enqueue_action = self
                .agy_lifecycles
                .entry(submitted_thread.id.clone())
                .or_default()
                .enqueue_prompt(queued_prompt);
            match enqueue_action {
                PromptEnqueueAction::DispatchNow(prompt) => {
                    self.dispatch_agy_prompt(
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
                        action_summary:
                            "等待 agy 空闲进程回收完成，即将经 session/load 恢复原会话…"
                                .to_string(),
                    };
                    let metrics = submitted_thread.turn_metrics.clone();
                    let _ = self.db.update_thread_state_and_metrics(
                        &submitted_thread.id,
                        &waiting_state,
                        &metrics,
                        now,
                    );
                    self.emit(CoreEvent::ThreadStateUpdated {
                        thread_id: submitted_thread.id.clone(),
                        state: waiting_state,
                        turn_metrics: metrics,
                    });
                    self.emit_agy_reclaim_report(
                        Some(&submitted_thread.id),
                        ReclaimPhase::Reclaiming,
                        Vec::new(),
                        format!(
                            "agy 回收中已暂存 {queue_len} 条消息，待旧进程归零后经 session/load 恢复并发送…"
                        ),
                        false,
                    );
                }
            }
        }
    }

    pub(super) fn settle_thread_pending_interactions(
        &mut self,
        local_tid: &str,
        reason: &str,
        now: i64,
    ) -> Vec<String> {
        let mut settled_ids = Vec::new();
        if let Ok(settled) = self
            .db
            .settle_all_pending_interactions(local_tid, reason, now)
        {
            for (updated_thread, interaction_id, resolution) in settled {
                settled_ids.push(interaction_id.clone());
                self.emit(CoreEvent::InteractionResolved {
                    updated_thread,
                    interaction_id,
                    resolution,
                });
            }
        }
        settled_ids
    }

    pub(super) fn settle_running_tools_for_thread(&mut self, local_tid: &str, now: i64) {
        if let Ok(updated_tools) = self.db.fail_running_tool_calls(local_tid, now) {
            for seq_item in updated_tools {
                self.emit(CoreEvent::TranscriptItemUpserted {
                    thread_id: local_tid.to_string(),
                    item: seq_item,
                });
            }
        }
    }

    pub(super) fn handle_resolve_interaction_command(
        &mut self,
        op: &str,
        thread_id: String,
        interaction_id: String,
        action: InteractionResolveAction,
        now: i64,
    ) {
        // B6 defense-in-depth: strip any `SESSION_APPROVAL_NOTE_MARKER` on non-Codex threads
        // so only Codex threads can ever persist or forward session-scoped approvals.
        let action = match action {
            InteractionResolveAction::Approval { approved, note } => {
                let is_codex = self
                    .db
                    .get_thread_metadata(&thread_id, now)
                    .ok()
                    .flatten()
                    .is_some_and(|meta| meta.harness == HarnessKind::Codex);
                let sanitized_note = if is_codex {
                    note
                } else {
                    note.and_then(|raw| {
                        let mut cur = raw.trim();
                        let mut stripped = false;
                        loop {
                            if cur == crate::model::SESSION_APPROVAL_NOTE_MARKER {
                                return None;
                            }
                            if let Some(rest) = cur
                                .strip_prefix(crate::model::SESSION_APPROVAL_NOTE_MARKER)
                                .and_then(|s| s.strip_prefix(':'))
                            {
                                cur = rest.trim();
                                stripped = true;
                            } else {
                                break;
                            }
                        }
                        if stripped {
                            (!cur.is_empty()).then(|| cur.to_string())
                        } else {
                            Some(raw)
                        }
                    })
                };
                InteractionResolveAction::Approval {
                    approved,
                    note: sanitized_note,
                }
            }
            other => other,
        };
        match self
            .db
            .resolve_interaction(&thread_id, &interaction_id, action, now)
        {
            Ok(Some((updated_thread, resolution))) => {
                if let Some(pending) = self.pending_server_requests.remove(&interaction_id)
                    && let Some(ref client) = self.codex_client
                {
                    let reply = pending.request.build_response(&resolution);
                    if let Err(err) = client.reply_server_request(&pending.request_key, reply) {
                        self.emit(CoreEvent::Error {
                            operation: op.to_string(),
                            message: format!("写回 Codex 双向请求响应失败：{}", err.message),
                        });
                    }
                }
                if let Some(pending) = self.pending_pi_interactions.remove(&interaction_id) {
                    if let Some(client) = self.pi_clients.get(&pending.local_thread_id) {
                        let reply = pending.request.build_response(&resolution);
                        if let Err(err) = client.respond_extension_ui(reply) {
                            self.emit(CoreEvent::Error {
                                operation: op.to_string(),
                                message: format!("写回 Pi extension_ui_response 失败：{}", err.message),
                            });
                        }
                    }
                    self.touch_pi_activity(&pending.local_thread_id);
                }
                if let Some(pending) = self.pending_agy_interactions.remove(&interaction_id) {
                    if let Some(client) = self.agy_clients.get(&pending.local_thread_id) {
                        let reply = match &pending.kind {
                            PendingAgyInteractionKind::Permission(req) => {
                                req.build_response(&resolution)
                            }
                            PendingAgyInteractionKind::Elicitation(req) => {
                                req.build_response(&resolution)
                            }
                        };
                        if let Err(err) = client.reply_server_request(&pending.request_key, reply) {
                            self.emit(CoreEvent::Error {
                                operation: op.to_string(),
                                message: format!("写回 agy ACP 双向请求响应失败：{}", err.message),
                            });
                        }
                    }
                    self.touch_agy_activity(&pending.local_thread_id);
                }
                if self.has_active_foreground_turn(&thread_id) {
                    self.record_child_turn_activity(&thread_id);
                }
                self.emit(CoreEvent::InteractionResolved {
                    updated_thread,
                    interaction_id,
                    resolution,
                });
                self.maybe_advance_long_session(&thread_id, now);
                self.drain_pending_watches_for_parent(&thread_id, now);
                self.drain_thread_mailbox_on_idle(&thread_id, now);
            }
            Ok(None) => {
                // Already resolved or settled; ensure no stale pending slot remains and never send twice.
                if let Some(pending) = self.pending_server_requests.remove(&interaction_id)
                    && let Some(ref client) = self.codex_client
                {
                    client.cancel_pending_server_request(&pending.request_key);
                }
                let _ = self.pending_pi_interactions.remove(&interaction_id);
                let _ = self.pending_agy_interactions.remove(&interaction_id);
            }
            Err(err) => self.emit(CoreEvent::Error {
                operation: op.to_string(),
                message: err.to_string(),
            }),
        }
    }

    pub(super) fn persist_and_emit_notice(&mut self, local_tid: &str, prefix: &str, text: String, now: i64) {
        let ts = crate::store::format_transcript_timestamp_label(now, now);
        let notice = TranscriptItem::system_notice(self.next_notice_id(prefix), text, ts);
        if let Ok(item_seq) = self.db.append_transcript_item(local_tid, &notice, now) {
            self.emit(CoreEvent::TranscriptItemAppended {
                thread_id: local_tid.to_string(),
                item: SequencedTranscriptItem {
                    item_seq,
                    item: notice,
                },
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_submit_prompt_inner(
        &mut self,
        op: &str,
        workspace_id: String,
        thread_id: Option<String>,
        content: String,
        harness: HarnessKind,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        origin: SubmitOrigin,
        references: Vec<ThreadReference>,
        annotations: Vec<crate::model::DraftAnnotation>,
        images: Vec<ImageAttachment>,
        now: i64,
    ) {
        // B2: Drain any staged new-thread Codex permission at entry so pre-flight validation
        // failures, DB errors, or non-user submissions never leave stale elevated permissions.
        let staged_codex_permission = if thread_id.is_none() && harness == HarnessKind::Codex {
            self.shared.take_staged_codex_thread_permission()
        } else {
            None
        };

        // B-2 defense-in-depth: never allow submitting prompts into an already-archived thread.
        if let Some(ref tid) = thread_id
            && self
                .db
                .get_thread_archived_at_ms(tid)
                .ok()
                .flatten()
                .is_some()
        {
            self.emit(CoreEvent::Error {
                operation: op.to_string(),
                message: "已归档会话仅支持查看，请先取消归档再继续对话".to_string(),
            });
            return;
        }

        // V3-14: Pre-flight validation when image attachments are present — NEVER silently drop
        // images (reject missing files, over-limit payloads, or known non-vision models upfront).
        if !images.is_empty() {
            if let Err(reason) = crate::model::validate_image_attachments_batch(
                &images,
                Some(self.db.attachments_dir()),
            ) {
                self.emit(CoreEvent::Error {
                    operation: op.to_string(),
                    message: reason,
                });
                return;
            }
            let existing_meta = thread_id
                .as_deref()
                .and_then(|tid| self.db.get_thread_metadata(tid, now).ok().flatten());
            let effective_harness = existing_meta
                .as_ref()
                .map(|m| m.harness)
                .unwrap_or(harness);
            let effective_model = model_id
                .clone()
                .map(|m| m.trim().to_string())
                .filter(|m| !m.is_empty())
                .or_else(|| existing_meta.as_ref().and_then(|m| m.model_id.clone()))
                .or_else(|| {
                    if thread_id.is_none() {
                        self.db
                            .get_harness_default_config(effective_harness)
                            .ok()
                            .and_then(|c| c.model_id)
                    } else {
                        None
                    }
                });
            let vision_check = match effective_harness {
                HarnessKind::Codex => crate::harness::validate_codex_model_supports_images(
                    &self.codex_catalog,
                    effective_model.as_deref(),
                ),
                HarnessKind::Pi => crate::harness::validate_pi_model_supports_images(
                    &self.pi_catalog,
                    effective_model.as_deref(),
                ),
                HarnessKind::Agy => {
                    let lookup_tid = thread_id.as_deref().unwrap_or(AGY_CATALOG_PROBE_KEY);
                    let prompt_cap = self
                        .agy_prompt_image_support
                        .get(lookup_tid)
                        .copied()
                        .flatten()
                        .or_else(|| {
                            self.agy_prompt_image_support
                                .get(AGY_CATALOG_PROBE_KEY)
                                .copied()
                                .flatten()
                        });
                    let cfg_opts = self
                        .agy_config_options
                        .get(lookup_tid)
                        .filter(|v| !v.is_empty())
                        .or_else(|| self.agy_config_options.get(AGY_CATALOG_PROBE_KEY))
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    let avail = self
                        .agy_available_models
                        .get(lookup_tid)
                        .filter(|v| !v.is_empty())
                        .or_else(|| self.agy_available_models.get(AGY_CATALOG_PROBE_KEY))
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    crate::harness::validate_agy_supports_images(
                        prompt_cap,
                        cfg_opts,
                        avail,
                        effective_model.as_deref(),
                    )
                }
            };
            if let Err(err) = vision_check {
                self.emit(CoreEvent::Error {
                    operation: op.to_string(),
                    message: err.message,
                });
                return;
            }
        }

        // WO-061: flush any active agy in-flight thought/text blocks BEFORE persisting the new
        // UserMessage so Turn 1's assistant item finalizes with `item_seq < Turn 2 UserMessage`
        // and Turn 2 allocates a fresh unique `item_id` instead of appending onto Turn 1.
        if let Some(ref tid) = thread_id
            && self.active_agy_turns.contains_key(tid)
        {
            self.flush_agy_thought_block(tid, now);
            self.flush_agy_text_block(tid, now);
            if let Some(turn) = self.active_agy_turns.get_mut(tid) {
                turn.last_persisted_text_item_id = None;
            }
        }

        // M4-09 / WO-032 / V3-11: User-visible transcript retains raw user text alongside
        // structured `references` chips, `annotations` metadata, and local `images` metadata;
        // Harness receives lightweight short-label + canonical URI hints and escaped numbered
        // `[#1]`/`[#2]` annotation blocks only (zero pollution of persisted `UserMessage.content`).
        let harness_prompt =
            crate::delegation::tools::format_prompt_with_references_and_annotations(
                &content,
                &references,
                &annotations,
            );
        match self.db.submit_prompt_with_attachments(
            &workspace_id,
            thread_id.as_deref(),
            &content,
            harness,
            model_id.as_deref(),
            thinking_level,
            &origin,
            &references,
            &annotations,
            &images,
            now,
        ) {
            Ok((mut thread, user_item, created_new_thread)) => {
                if origin.is_user()
                    && created_new_thread
                    && thread.harness == HarnessKind::Codex
                    && let Some(staged_mode) = staged_codex_permission
                {
                    let _ = self.db.update_thread_permission_mode(
                        &thread.id,
                        Some(&staged_mode),
                        now,
                    );
                    thread.permission_mode = Some(staged_mode);
                }
                let submitted_thread = thread.clone();
                let had_stale_recovery = self
                    .pending_disconnect_checks
                    .remove(&submitted_thread.id)
                    .is_some()
                    | self
                        .pending_disconnect_retries
                        .remove(&submitted_thread.id)
                        .is_some();
                if had_stale_recovery {
                    self.emit(CoreEvent::DisconnectRecoveryResolved {
                        thread_id: submitted_thread.id.clone(),
                        accepted_by_native: false,
                        message: "已发起新回合，旧断连核对已清除".to_string(),
                    });
                }
                self.emit(CoreEvent::PromptSubmitted {
                    thread,
                    user_item,
                    created_new_thread,
                    origin,
                });
                self.enqueue_and_dispatch_prompt_with_images(
                    submitted_thread,
                    harness_prompt,
                    images,
                    model_id,
                    thinking_level,
                    now,
                );
            }
            Err(err) => self.emit(CoreEvent::Error {
                operation: op.to_string(),
                message: err.to_string(),
            }),
        }
    }

    /// Applies per-thread `model_id` / `thinking_level` updates to an individual thread row (and
    /// idle live Pi/Agy session if attached) without ever mutating global local harness defaults.
    pub(super) fn apply_thread_config_update(
        &mut self,
        thread_id: &str,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        now: i64,
    ) -> Result<Option<CoreEvent>, String> {
        let live_result: Result<(), String> = (|| {
            let mut applied_live_pi = false;
            if !self.active_pi_turns.contains_key(thread_id)
                && let Some(client) = self.pi_clients.get(thread_id)
            {
                if let Some(ref mid) = model_id {
                    let Some((provider, id)) = split_pi_model_ref(mid, &self.pi_catalog) else {
                        return Err(format!("Pi 模型 '{}' 不在当前可用模型目录中", mid.trim()));
                    };
                    client
                        .set_model(&provider, &id)
                        .map_err(|err| err.to_string())?;
                    applied_live_pi = true;
                }
                if let Some(level) = thinking_level {
                    let wire_level = validate_pi_thinking_level(
                        &self.pi_catalog,
                        &self.pi_thinking_levels,
                        model_id.as_deref(),
                        level,
                    )
                    .map_err(|err| err.to_string())?;
                    client
                        .set_thinking_level(wire_level)
                        .map_err(|err| err.to_string())?;
                    applied_live_pi = true;
                }
            }
            if applied_live_pi {
                self.touch_pi_activity(thread_id);
            }
            if !self.active_agy_turns.contains_key(thread_id)
                && let Some(sid) = self.agy_session_ids.get(thread_id).cloned()
            {
                self.apply_agy_config_overrides(
                    thread_id,
                    &sid,
                    model_id.as_deref(),
                    thinking_level,
                )
                .map_err(|err| err.to_string())?;
                self.touch_agy_activity(thread_id);
            }
            Ok(())
        })();
        match live_result {
            Ok(()) => self
                .db
                .update_thread_config(thread_id, model_id.as_deref(), thinking_level, now)
                .map(|updated| {
                    if updated {
                        Some(CoreEvent::ThreadConfigUpdated {
                            thread_id: thread_id.to_string(),
                            model_id,
                            thinking_level,
                        })
                    } else {
                        None
                    }
                })
                .map_err(|e| e.to_string()),
            Err(err) => Err(err),
        }
    }

    /// Emit a stop only after SQLite has committed the turn and its final transcript.
    pub(super) fn finish_stopped_turn(
        &mut self,
        thread_id: &str,
        force: bool,
        watchdog_reason: Option<&str>,
        now: i64,
    ) -> bool {
        match self.db.stop_turn_with_force(thread_id, force, now) {
            Ok(Some((updated_thread, outcome, mut notice_item))) => {
                if let Some(reason) = watchdog_reason {
                    let notice = TranscriptItem::system_notice(
                        notice_item.item.id().to_string(),
                        reason,
                        "刚刚",
                    );
                    if matches!(self.db.update_transcript_item(thread_id, &notice), Ok(true)) {
                        notice_item.item = notice;
                    }
                }
                self.emit(CoreEvent::TurnStopped {
                    updated_thread,
                    outcome,
                    notice_item,
                });
                true
            }
            Ok(None) => false,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: "StopTurn".into(),
                    message: err.to_string(),
                });
                false
            }
        }
    }

    pub(super) fn handle_command(&mut self, cmd: UiCommand) {
        let op = cmd.kind_name();
        let now = unix_epoch_ms();

        match cmd {
            UiCommand::SubmitPrompt {
                workspace_id,
                thread_id,
                content,
                harness,
                model_id,
                thinking_level,
                origin,
                references,
            } => {
                self.handle_submit_prompt_inner(
                    op,
                    workspace_id,
                    thread_id,
                    content,
                    harness,
                    model_id,
                    thinking_level,
                    origin,
                    references,
                    Vec::new(),
                    Vec::new(),
                    now,
                );
                return;
            }
            UiCommand::SubmitAnnotatedPrompt {
                workspace_id,
                thread_id,
                content,
                harness,
                model_id,
                thinking_level,
                origin,
                references,
                annotations,
            } => {
                self.handle_submit_prompt_inner(
                    op,
                    workspace_id,
                    thread_id,
                    content,
                    harness,
                    model_id,
                    thinking_level,
                    origin,
                    references,
                    annotations,
                    Vec::new(),
                    now,
                );
                return;
            }
            UiCommand::SubmitMediaPrompt {
                workspace_id,
                thread_id,
                content,
                harness,
                model_id,
                thinking_level,
                origin,
                references,
                annotations,
                images,
            } => {
                self.handle_submit_prompt_inner(
                    op,
                    workspace_id,
                    thread_id,
                    content,
                    harness,
                    model_id,
                    thinking_level,
                    origin,
                    references,
                    annotations,
                    images,
                    now,
                );
                return;
            }
            UiCommand::StopTurn { thread_id } => {
                self.record_delegation_terminal_for_child(
                    &thread_id,
                    DelegationPhase::Cancelled,
                    Some("会话回合已主动中止"),
                    now,
                );
                let _ = cancel_undelivered_watches_for_target(
                    &mut self.db,
                    &thread_id,
                    "目标会话已主动取消",
                    now,
                );
                let active_turn = self.active_turns.remove(&thread_id);
                let _cancelled_launch = self.pending_turn_launches.cancel(&thread_id);
                if let Some(ref turn) = active_turn {
                    if !turn.turn_id.trim().is_empty() {
                        self.cancelled_codex_turns
                            .entry(thread_id.clone())
                            .or_default()
                            .insert(turn.turn_id.clone());
                    } else {
                        *self
                            .codex_cancelled_unconfirmed_launches
                            .entry(thread_id.clone())
                            .or_insert(0) += 1;
                    }
                }
                let active_pi_turn = self.active_pi_turns.remove(&thread_id);
                // R-014 Note 1: flush in-flight agy streamed thought/text to SQLite BEFORE
                // removing `active_agy_turns` so partial output before StopTurn is never lost.
                self.flush_agy_thought_block(&thread_id, now);
                self.flush_agy_text_block(&thread_id, now);
                let active_agy_turn = self.active_agy_turns.remove(&thread_id);
                self.agy_inflight_tools_by_wire_id.remove(&thread_id);
                self.clear_child_turn_activity(&thread_id);
                // R-010: drop any mid-reclaim buffered prompts belonging to the stopped thread.
                let removed_codex_queued = self
                    .codex_lifecycle
                    .remove_queued_prompts(|p| p.thread.id == thread_id)
                    + self.shared.remove_deferred_codex_prompts(&thread_id);
                if removed_codex_queued > 0 {
                    let remaining = self.codex_lifecycle.queued_prompt_count();
                    self.emit_reclaim_report(
                        ReclaimPhase::Reclaiming,
                        Vec::new(),
                        if remaining == 0 {
                            "已取消回收暂存消息，继续等待旧进程归零…".to_string()
                        } else {
                            format!(
                                "已取消当前会话暂存消息，回收队列仍余 {remaining} 条待发消息…"
                            )
                        },
                    );
                }
                let removed_pi_queued = self
                    .pi_lifecycles
                    .get_mut(&thread_id)
                    .map_or(0, |q| q.remove_queued_prompts(|p| p.thread.id == thread_id));
                if removed_pi_queued > 0 {
                    let remaining = self.total_pi_queued_prompts();
                    self.emit_pi_reclaim_report(
                        Some(&thread_id),
                        ReclaimPhase::Reclaiming,
                        Vec::new(),
                        if remaining == 0 {
                            "已取消 Pi 回收暂存消息，继续等待旧进程归零…".to_string()
                        } else {
                            format!(
                                "已取消当前 Pi 会话暂存消息，回收队列仍余 {remaining} 条待发消息…"
                            )
                        },
                        false,
                    );
                }
                let removed_agy_queued = self
                    .agy_lifecycles
                    .get_mut(&thread_id)
                    .map_or(0, |q| q.remove_queued_prompts(|p| p.thread.id == thread_id));
                if removed_agy_queued > 0 {
                    let remaining = self.total_agy_queued_prompts();
                    self.emit_agy_reclaim_report(
                        Some(&thread_id),
                        ReclaimPhase::Reclaiming,
                        Vec::new(),
                        if remaining == 0 {
                            "已取消 agy 回收暂存消息，继续等待旧进程归零…".to_string()
                        } else {
                            format!(
                                "已取消当前 agy 会话暂存消息，回收队列仍余 {remaining} 条待发消息…"
                            )
                        },
                        false,
                    );
                }
                let removed_queued = removed_codex_queued + removed_pi_queued + removed_agy_queued;
                self.on_long_session_compaction_finished(&thread_id, false, now);
                let pending_ids: Vec<String> = self
                    .pending_server_requests
                    .iter()
                    .filter(|(_, p)| p.local_thread_id == thread_id)
                    .map(|(iid, _)| iid.clone())
                    .collect();
                for interaction_id in &pending_ids {
                    if let Some(pending) = self.pending_server_requests.remove(interaction_id)
                        && let Some(ref client) = self.codex_client
                    {
                        let _ = client.reply_server_request(
                            &pending.request_key,
                            pending.request.build_cancel_response("已随回合取消结清"),
                        );
                    }
                }
                let pending_pi_ids: Vec<String> = self
                    .pending_pi_interactions
                    .iter()
                    .filter(|(_, p)| p.local_thread_id == thread_id)
                    .map(|(iid, _)| iid.clone())
                    .collect();
                for interaction_id in &pending_pi_ids {
                    if let Some(pending) = self.pending_pi_interactions.remove(interaction_id)
                        && let Some(client) = self.pi_clients.get(&thread_id)
                    {
                        let _ = client
                            .respond_extension_ui(pending.request.build_cancel_response());
                    }
                }
                let pending_agy_ids: Vec<String> = self
                    .pending_agy_interactions
                    .iter()
                    .filter(|(_, p)| p.local_thread_id == thread_id)
                    .map(|(iid, _)| iid.clone())
                    .collect();
                for interaction_id in &pending_agy_ids {
                    if let Some(pending) = self.pending_agy_interactions.remove(interaction_id)
                        && let Some(client) = self.agy_clients.get(&thread_id)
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
                if let Some(ref turn) = active_turn
                    && !turn.turn_id.trim().is_empty()
                    && let Some(ref client) = self.codex_client
                    && client
                        .turn_interrupt(&turn.native_thread_id, &turn.turn_id)
                        .is_ok()
                {
                    self.interrupting_turns
                        .insert(thread_id.clone(), turn.turn_id.clone());
                }
                if let Some(client) = self.pi_clients.get(&thread_id) {
                    let _ = client.cancel_all_pending_extension_ui();
                    if active_pi_turn.is_some() || !pending_pi_ids.is_empty() {
                        // R-012: record the aborted turn token so a late `AgentEnd` from the
                        // aborted turn cannot delete or clobber a newly started `ActivePiTurn`.
                        if let Some(ref stopped_pi) = active_pi_turn {
                            self.pi_aborted_turn_tokens
                                .entry(thread_id.clone())
                                .or_default()
                                .push_back((stopped_pi.turn_token, stopped_pi.agent_started));
                        }
                        let _ = client.abort();
                    }
                    self.touch_pi_activity(&thread_id);
                }
                if let Some(client) = self.agy_clients.get(&thread_id) {
                    let _ = client.cancel_all_pending_server_requests();
                    if active_agy_turn.is_some() || !pending_agy_ids.is_empty() {
                        if let Some(ref stopped_agy) = active_agy_turn {
                            let aborted = self
                                .agy_aborted_prompt_ids
                                .entry(thread_id.clone())
                                .or_default();
                            aborted.extend(stopped_agy.in_flight_prompt_ids.iter().copied());
                        }
                        if let Some(sid) = self.agy_session_ids.get(&thread_id) {
                            let _ = client.session_cancel(sid);
                        }
                    }
                    self.touch_agy_activity(&thread_id);
                }
                if active_agy_turn.is_some() {
                    self.settle_running_tools_for_thread(&thread_id, now);
                }
                let settled =
                    self.settle_thread_pending_interactions(&thread_id, "已随回合取消结清", now);
                let force_stop = active_turn.is_some()
                    || active_pi_turn.is_some()
                    || active_agy_turn.is_some()
                    || !settled.is_empty()
                    || removed_queued > 0;
                self.finish_stopped_turn(&thread_id, force_stop, None, now);
                self.drain_pending_watches_for_parent(&thread_id, now);
                self.drain_thread_mailbox_on_idle(&thread_id, now);
                return;
            }
            UiCommand::ResolveApproval {
                thread_id,
                interaction_id,
                approved,
                note,
            } => {
                self.handle_resolve_interaction_command(
                    op,
                    thread_id,
                    interaction_id,
                    InteractionResolveAction::Approval { approved, note },
                    now,
                );
                return;
            }
            UiCommand::ResolveApprovalForSession {
                thread_id,
                interaction_id,
                note,
            } => {
                let encoded_note =
                    crate::model::InteractionResolution::encode_session_approval_note(note);
                self.handle_resolve_interaction_command(
                    op,
                    thread_id,
                    interaction_id,
                    InteractionResolveAction::Approval {
                        approved: true,
                        note: Some(encoded_note),
                    },
                    now,
                );
                return;
            }
            UiCommand::ResolveQuestion {
                thread_id,
                interaction_id,
                selected_options,
                free_text,
            } => {
                self.handle_resolve_interaction_command(
                    op,
                    thread_id,
                    interaction_id,
                    InteractionResolveAction::Question {
                        selected_options,
                        free_text,
                    },
                    now,
                );
                return;
            }
            UiCommand::ResolveMultiQuestion {
                thread_id,
                interaction_id,
                answers,
            } => {
                self.handle_resolve_interaction_command(
                    op,
                    thread_id,
                    interaction_id,
                    InteractionResolveAction::MultiQuestion { answers },
                    now,
                );
                return;
            }
            UiCommand::CancelQuestion {
                thread_id,
                interaction_id,
            } => {
                self.handle_resolve_interaction_command(
                    op,
                    thread_id,
                    interaction_id,
                    InteractionResolveAction::CancelQuestion,
                    now,
                );
                return;
            }
            UiCommand::MarkChangesRead { thread_id } => {
                if let Err(err) = self.db.mark_thread_changes_read(&thread_id) {
                    self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: err.to_string(),
                    });
                }
                return;
            }
            UiCommand::RefreshModels { harness } => {
                if harness == HarnessKind::Codex {
                    // R-010: never bypass the serial lifecycle queue during an in-flight reclaim.
                    if self.codex_lifecycle.is_reclaiming() {
                        let msg =
                            "Codex 空闲回收正在进行中，暂不可刷新模型列表，请待旧进程退出后再试"
                                .to_string();
                        self.emit_reclaim_report(ReclaimPhase::Reclaiming, Vec::new(), msg.clone());
                        self.emit(CoreEvent::Error {
                            operation: op.to_string(),
                            message: msg,
                        });
                        return;
                    }
                    match self
                        .ensure_codex_client()
                        .and_then(CodexClient::list_all_models)
                    {
                        Ok(raw_models) => {
                            self.codex_catalog = raw_models.clone();
                            let models: Vec<ModelOption> = raw_models
                                .into_iter()
                                .filter(|m| !m.hidden)
                                .map(|m| m.to_model_option())
                                .collect();
                            let mut union_levels: Vec<ThinkingLevel> = Vec::new();
                            for model in &models {
                                for &lvl in &model.supported_thinking_levels {
                                    if !union_levels.contains(&lvl) {
                                        union_levels.push(lvl);
                                    }
                                }
                            }
                            let ordered_levels: Vec<ThinkingLevel> = ThinkingLevel::ALL
                                .iter()
                                .copied()
                                .filter(|lvl| union_levels.contains(lvl))
                                .collect();
                            self.emit(CoreEvent::ModelsLoaded { harness, models });
                            if !ordered_levels.is_empty() {
                                self.emit(CoreEvent::ThinkingLevelsLoaded {
                                    harness,
                                    levels: ordered_levels,
                                });
                            }
                        }
                        Err(err) => self.emit(CoreEvent::Error {
                            operation: op.to_string(),
                            message: err.message,
                        }),
                    }
                } else if harness == HarnessKind::Pi {
                    if let Some(live_tid) = self.pi_clients.keys().next().cloned() {
                        if let Some(client) = self.pi_clients.remove(&live_tid) {
                            self.refresh_pi_catalog_from(&client);
                            self.pi_clients.insert(live_tid, client);
                        }
                    } else if let Some(ref factory) = self.pi_factory {
                        let req = PiSessionLaunchRequest {
                            local_thread_id: "__pi-catalog-probe__".to_string(),
                            cwd: None,
                            session_file: None,
                            append_system_prompt: None,
                            env: Vec::new(),
                        };
                        match factory(&req) {
                            Ok(mut probe) => {
                                self.refresh_pi_catalog_from(&probe);
                                let _ = probe.shutdown(Duration::from_secs(2));
                            }
                            Err(err) => self.emit(CoreEvent::Error {
                                operation: op.to_string(),
                                message: err.message,
                            }),
                        }
                    }
                } else if harness == HarnessKind::Agy {
                    if self
                        .agy_lifecycles
                        .values()
                        .any(ProcessLifecycleQueue::is_reclaiming)
                    {
                        let msg =
                            "agy 空闲回收正在进行中，暂不可刷新模型列表，请待旧进程退出后再试"
                                .to_string();
                        self.emit_agy_reclaim_report(
                            None,
                            ReclaimPhase::Reclaiming,
                            Vec::new(),
                            msg.clone(),
                            false,
                        );
                        self.emit(CoreEvent::Error {
                            operation: op.to_string(),
                            message: msg,
                        });
                        return;
                    }
                    let live_catalog = self.agy_clients.keys().find_map(|live_tid| {
                        let opts = self
                            .agy_config_options
                            .get(live_tid)
                            .cloned()
                            .unwrap_or_default();
                        let avail = self
                            .agy_available_models
                            .get(live_tid)
                            .cloned()
                            .unwrap_or_default();
                        let (projected_models, _, _, _) =
                            project_agy_config_options(&opts, &avail, None);
                        (!projected_models.is_empty()).then_some((opts, avail))
                    });
                    if let Some((opts, avail)) = live_catalog {
                        let _ = self.emit_agy_catalog(&opts, &avail, None);
                    } else if let Some(ref factory) = self.agy_factory {
                        let cwd = self
                            .db
                            .list_projects(now)
                            .ok()
                            .and_then(|projects| {
                                projects
                                    .into_iter()
                                    .map(|p| PathBuf::from(p.path))
                                    .find(|p| p.is_dir())
                            })
                            .or_else(|| std::env::current_dir().ok());
                        let cwd_str = cwd
                            .as_ref()
                            .map(|p| p.to_string_lossy().to_string())
                            .unwrap_or_else(|| ".".to_string());
                        let req = AgySessionLaunchRequest {
                            local_thread_id: AGY_CATALOG_PROBE_KEY.to_string(),
                            cwd,
                            env: Vec::new(),
                            require_skip_permissions: false,
                        };
                        match factory(&req) {
                            Ok(mut probe) => {
                                let res = probe.initialize().and_then(|init_res| {
                                    probe.session_new(&cwd_str, &[]).map(|mut open_res| {
                                        if open_res.config_options.is_empty() {
                                            while let Ok(ev) = probe.event_receiver().try_recv() {
                                                if let AgyEvent::SessionUpdate {
                                                    update:
                                                        AgySessionUpdate::ConfigUpdate {
                                                            config_options,
                                                        },
                                                    ..
                                                } = ev
                                                    && !config_options.is_empty()
                                                {
                                                    open_res.config_options = config_options;
                                                }
                                            }
                                        }
                                        (init_res, open_res)
                                    })
                                });
                                let _ = probe.shutdown(Duration::from_secs(2));
                                match res {
                                    Ok((init_res, open_res)) => {
                                        let (projected_models, _, _, _) =
                                            project_agy_config_options(
                                                &open_res.config_options,
                                                &open_res.available_models,
                                                open_res.current_model_id.as_deref(),
                                            );
                                        if projected_models.is_empty() {
                                            self.emit(CoreEvent::Error {
                                                operation: op.to_string(),
                                                message: "agy ACP 未返回可用模型列表".to_string(),
                                            });
                                        } else {
                                            self.agy_prompt_image_support.insert(
                                                AGY_CATALOG_PROBE_KEY.to_string(),
                                                init_res.supports_image_prompt,
                                            );
                                            self.agy_config_options.insert(
                                                AGY_CATALOG_PROBE_KEY.to_string(),
                                                open_res.config_options.clone(),
                                            );
                                            self.agy_available_models.insert(
                                                AGY_CATALOG_PROBE_KEY.to_string(),
                                                open_res.available_models.clone(),
                                            );
                                            let _ = self.emit_agy_catalog(
                                                &open_res.config_options,
                                                &open_res.available_models,
                                                open_res.current_model_id.as_deref(),
                                            );
                                            if let Some(ref modes) = open_res.modes
                                                && !modes.available_modes.is_empty()
                                            {
                                                self.emit(CoreEvent::AgyModesLoaded {
                                                    modes: crate::model::AgyModeOption::ensure_dangerously_skip_permissions(
                                                        modes
                                                            .available_modes
                                                            .iter()
                                                            .map(AgyModeEntry::to_mode_option)
                                                            .collect(),
                                                    ),
                                                });
                                            }
                                        }
                                    }
                                    Err(err) => self.emit(CoreEvent::Error {
                                        operation: op.to_string(),
                                        message: err.message,
                                    }),
                                }
                            }
                            Err(err) => self.emit(CoreEvent::Error {
                                operation: op.to_string(),
                                message: err.message,
                            }),
                        }
                    } else {
                        self.emit(CoreEvent::Error {
                            operation: op.to_string(),
                            message: "agy ACP 适配器未启用，无法查询模型列表".to_string(),
                        });
                    }
                }
                return;
            }
            UiCommand::SetAgySessionMode { thread_id, mode_id } => {
                let normalized_mode = crate::model::AgyModeOption::normalize_mode_id(&mode_id);
                if normalized_mode.is_empty() {
                    self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: "agy 模式 ID 不能为空".to_string(),
                    });
                    return;
                }
                let Some(thread) = self
                    .db
                    .get_thread_metadata(&thread_id, now)
                    .ok()
                    .flatten()
                else {
                    self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: format!("thread '{thread_id}' not found"),
                    });
                    return;
                };
                if thread.harness != HarnessKind::Agy {
                    self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: format!(
                            "当前会话 Harness 为 {}，仅本地 agy 会话支持 4 档执行模式切换",
                            thread.harness.label()
                        ),
                    });
                    return;
                }
                if self.agy_factory.is_none() {
                    self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: "agy ACP 适配器未启用，无法切换执行模式".to_string(),
                    });
                    return;
                }
                let wants_skip =
                    crate::model::AgyModeOption::is_dangerously_skip_permissions_mode_id(
                        &normalized_mode,
                    );
                let res = self
                    .ensure_agy_client_for_thread_with_launch_hint(
                        &thread.id,
                        &thread.workspace_id,
                        None,
                        wants_skip,
                        now,
                    )
                    .and_then(|ensure| {
                        let client = self
                            .agy_clients
                            .get(&thread.id)
                            .ok_or_else(|| HarnessError::new("agy ACP 会话进程未就绪"))?;
                        client.session_set_mode(&ensure.session_id, &normalized_mode)
                    });
                match res {
                    Ok(()) => {
                        self.touch_agy_activity(&thread.id);
                        self.agy_current_modes
                            .insert(thread.id.clone(), normalized_mode.clone());
                        let _ = self.db.update_thread_permission_mode(
                            &thread.id,
                            Some(&normalized_mode),
                            now,
                        );
                        let _ = self.db.append_journal_event(
                            Some(&thread.id),
                            "agy.mode.set",
                            &serde_json::json!({ "mode_id": normalized_mode }).to_string(),
                            now,
                        );
                        self.emit(CoreEvent::SessionModeUpdated {
                            thread_id: thread.id,
                            mode_id: normalized_mode,
                        });
                    }
                    Err(err) => self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: err.message,
                    }),
                }
                return;
            }
            UiCommand::SetThreadPermissionMode { thread_id, mode_id } => {
                let Some(normalized_mode) = crate::model::normalize_codex_permission_mode(&mode_id)
                else {
                    self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: format!("不支持的 Codex 权限模式：{mode_id}"),
                    });
                    return;
                };
                let Some(thread) = self
                    .db
                    .get_thread_metadata(&thread_id, now)
                    .ok()
                    .flatten()
                else {
                    self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: format!("thread '{thread_id}' not found"),
                    });
                    return;
                };
                if thread.harness != HarnessKind::Codex {
                    self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: format!(
                            "当前会话 Harness 为 {}，仅本地 Codex 会话支持此权限模式切换",
                            thread.harness.label()
                        ),
                    });
                    return;
                }
                if let Err(err) = self.db.update_thread_permission_mode(
                    &thread.id,
                    Some(&normalized_mode),
                    now,
                ) {
                    self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: err.to_string(),
                    });
                    return;
                }
                let _ = self.db.append_journal_event(
                    Some(&thread.id),
                    "codex.permission.set",
                    &serde_json::json!({ "mode_id": normalized_mode }).to_string(),
                    now,
                );
                self.emit(CoreEvent::SessionModeUpdated {
                    thread_id: thread.id.clone(),
                    mode_id: normalized_mode,
                });
                if self.active_turns.contains_key(&thread.id) {
                    self.persist_and_emit_notice(
                        &thread.id,
                        "codex-permission-next-turn",
                        "Codex 权限模式已更新，将于下一条消息生效。".to_string(),
                        now,
                    );
                }
                return;
            }
            UiCommand::StageNewCodexThreadPermission { mode_id } => {
                match mode_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(raw) => {
                        let Some(normalized) = crate::model::normalize_codex_permission_mode(raw)
                        else {
                            self.emit(CoreEvent::Error {
                                operation: op.to_string(),
                                message: format!("不支持的 Codex 权限模式：{raw}"),
                            });
                            return;
                        };
                        self.shared.stage_codex_thread_permission(Some(normalized));
                    }
                    None => {
                        self.shared.stage_codex_thread_permission(None);
                    }
                }
                return;
            }
            UiCommand::EditAndRerunAgyMessage {
                thread_id,
                item_id,
                new_content,
            } => {
                self.handle_edit_and_rerun_agy_message(thread_id, item_id, new_content, now);
                return;
            }
            UiCommand::SampleMemoryTelemetry => {
                self.sample_and_emit_memory();
                return;
            }
            UiCommand::ReclaimIdleProcess { harness } => {
                self.handle_reclaim_idle_process(harness, now);
                return;
            }
            UiCommand::PreparePiSession { thread_id } => {
                self.handle_prepare_pi_session(thread_id, now);
                return;
            }
            UiCommand::CheckDisconnectRecovery { thread_id } => {
                self.handle_check_disconnect_recovery(thread_id, now);
                return;
            }
            UiCommand::ConfirmDisconnectRetry { thread_id } => {
                self.handle_confirm_disconnect_retry(thread_id, now);
                return;
            }
            UiCommand::DismissDisconnectRetry { thread_id } => {
                self.handle_dismiss_disconnect_retry(thread_id, now);
                return;
            }
            _ => {}
        }

        let result: Result<Option<CoreEvent>, String> = match cmd {
            UiCommand::LoadInitialState { thread_page_size } => self
                .db
                .load_initial_snapshot(thread_page_size, now)
                .map(|mut snap| {
                    snap.local_host_identity = Some(self.host_identity.summary());
                    if snap.peer_relay_url.is_none() {
                        snap.peer_relay_url = self.peer_relay_url.clone();
                    }
                    Some(CoreEvent::InitialStateLoaded(snap))
                })
                .map_err(|e| e.to_string()),
            UiCommand::HydratePinnedThreads { thread_ids } => self
                .db
                .load_active_thread_summaries_by_ids(&thread_ids, now)
                .map(|threads| Some(CoreEvent::PinnedThreadsHydrated { threads }))
                .map_err(|e| e.to_string()),
            UiCommand::OpenWorkspace { path } => self
                .db
                .open_or_create_project(&path, now)
                .and_then(|project| {
                    let projects = self.db.list_projects(now)?;
                    Ok(Some(CoreEvent::WorkspaceOpened { project, projects }))
                })
                .map_err(|e| e.to_string()),
            UiCommand::OpenUncategorizedWorkspace => self
                .db
                .open_or_create_uncategorized_project(now)
                .and_then(|project| {
                    let projects = self.db.list_projects(now)?;
                    Ok(Some(CoreEvent::WorkspaceOpened { project, projects }))
                })
                .map_err(|e| e.to_string()),
            UiCommand::RemoveWorkspaceMigrateToUncategorized { project_id } => match self
                .db
                .remove_workspace_migrate_to_uncategorized(&project_id, now)
            {
                Err(e) => Err(e.to_string()),
                Ok((migrated_threads, projects)) => {
                    self.remote_watch_subscribers.retain(|tid, _| {
                        self.db
                            .get_thread_metadata(tid, now)
                            .ok()
                            .flatten()
                            .and_then(|meta| {
                                self.db
                                    .resolve_authorized_shared_workspace_for_project(
                                        &meta.workspace_id,
                                    )
                                    .ok()
                                    .flatten()
                            })
                            .is_some()
                    });
                    self.db
                        .list_shared_workspaces(false)
                        .map(|shared_workspaces| {
                            Some(CoreEvent::WorkspaceRemoved {
                                project_id,
                                migrated_threads,
                                projects,
                                shared_workspaces,
                            })
                        })
                        .map_err(|e| e.to_string())
                }
            },
            UiCommand::SetProjectWorktreePolicy { project_id, policy } => self
                .db
                .set_project_worktree_policy(&project_id, policy, now)
                .and_then(|project| {
                    let projects = self.db.list_projects(now)?;
                    Ok(Some(CoreEvent::ProjectWorktreePolicyUpdated {
                        project,
                        projects,
                    }))
                })
                .map_err(|e| e.to_string()),
            UiCommand::CreateThread {
                workspace_id,
                title,
                harness,
                model_id,
                thinking_level,
                native_session_id,
            } => self
                .db
                .create_thread(
                    &workspace_id,
                    &title,
                    harness,
                    model_id.as_deref(),
                    thinking_level,
                    native_session_id.as_deref(),
                    now,
                )
                .and_then(|thread| {
                    let tail_page = self.db.load_transcript_tail(&thread.id, 40)?;
                    Ok(Some(CoreEvent::ThreadCreated { thread, tail_page }))
                })
                .map_err(|e| e.to_string()),
            UiCommand::SelectThread {
                thread_id,
                tail_limit,
            } => self.handle_select_thread_command(thread_id, None, tail_limit, now),
            UiCommand::SelectThreadAtSeq {
                thread_id,
                target_seq,
                tail_limit,
            } => self.handle_select_thread_command(thread_id, Some(target_seq), tail_limit, now),
            UiCommand::SearchThreads {
                query,
                inbox_only,
                page,
                page_size,
            } => self
                .db
                .search_threads(&query, inbox_only, page, page_size, now)
                .map(|res| Some(CoreEvent::SearchResults(res)))
                .map_err(|e| e.to_string()),
            UiCommand::LoadOlderTranscriptPage {
                thread_id,
                before_seq,
                limit,
            } => self
                .db
                .load_transcript_before(&thread_id, before_seq, limit)
                .map(|page| Some(CoreEvent::OlderTranscriptPageLoaded(page)))
                .map_err(|e| e.to_string()),
            UiCommand::LoadNewerTranscriptPage {
                thread_id,
                after_seq,
                limit,
            } => self
                .db
                .load_transcript_after(&thread_id, after_seq, limit)
                .map(|page| Some(CoreEvent::NewerTranscriptPageLoaded(page)))
                .map_err(|e| e.to_string()),
            UiCommand::LoadTranscriptUntilSeq {
                thread_id,
                target_seq,
                before_seq,
            } => self
                .db
                .load_transcript_page_until_seq(&thread_id, target_seq, before_seq)
                .map(|page| Some(CoreEvent::OlderTranscriptPageLoaded(page)))
                .map_err(|e| e.to_string()),
            UiCommand::LoadThreadPromptAnchors { thread_id } => self
                .emit_thread_prompt_anchors(&thread_id)
                .map(|()| None),
            UiCommand::LoadPayloadChunk {
                thread_id,
                item_id,
                range,
            } => match self.db.read_payload_slice(&thread_id, &item_id, range) {
                Ok(Some(slice)) => Ok(Some(CoreEvent::PayloadChunkLoaded(slice))),
                Ok(None) => Err(format!(
                    "payload blob '{item_id}' in thread '{thread_id}' not found"
                )),
                Err(e) => Err(e.to_string()),
            },
            UiCommand::SaveDraft { payload } => {
                let draft_key = payload.draft_key.clone();
                let version = payload.version;
                let saved_len = payload.text.len();
                self.db
                    .save_draft(&payload, now)
                    .map(|applied| {
                        Some(CoreEvent::DraftSaved {
                            draft_key,
                            version,
                            saved_len,
                            applied,
                        })
                    })
                    .map_err(|e| e.to_string())
            }
            UiCommand::UpdateThreadConfig {
                thread_id,
                model_id,
                thinking_level,
            } => self.apply_thread_config_update(&thread_id, model_id, thinking_level, now),
            UiCommand::UpdateNativeSessionId {
                thread_id,
                native_session_id,
            } => self
                .db
                .update_thread_native_session(&thread_id, native_session_id.as_deref(), now)
                .map(|updated| {
                    if updated {
                        Some(CoreEvent::NativeSessionUpdated {
                            thread_id,
                            native_session_id,
                        })
                    } else {
                        None
                    }
                })
                .map_err(|e| e.to_string()),
            UiCommand::AppendTranscriptItem { thread_id, item } => self
                .db
                .append_transcript_item(&thread_id, &item, now)
                .map(|item_seq| {
                    Some(CoreEvent::TranscriptItemAppended {
                        thread_id,
                        item: SequencedTranscriptItem {
                            item_seq,
                            item: *item,
                        },
                    })
                })
                .map_err(|e| e.to_string()),
            UiCommand::PutPayloadBlob {
                thread_id,
                item_id,
                kind,
                content,
            } => self
                .db
                .put_payload_blob(&item_id, &thread_id, kind, &content, now)
                .map(|meta| Some(CoreEvent::PayloadBlobStored { meta }))
                .map_err(|e| e.to_string()),
            UiCommand::ExtractThreadReferenceExcerpt {
                target_draft_key,
                reference,
                max_bytes,
            } => {
                if reference.is_remote() {
                    self.dispatch_extract_remote_thread_reference_excerpt(
                        target_draft_key,
                        reference,
                        max_bytes,
                    );
                    Ok(None)
                } else if let Some(pinned_seq) = reference.pinned_item_seq {
                    let budget = if max_bytes == 0 {
                        DEFAULT_MANUAL_EXCERPT_MAX_BYTES
                    } else {
                        max_bytes.min(MAX_MANUAL_EXCERPT_BYTES)
                    };
                    let target_tid = reference.thread_id.trim().to_string();
                    let excerpt = if !target_tid.is_empty()
                        && let Ok(pinned_view) =
                            self.db.read_thread_item_at_seq(&target_tid, pinned_seq, budget)
                        && let Some(item) = pinned_view.item
                    {
                        let meta = self.db.get_thread_metadata(&target_tid, now).ok().flatten();
                        let title = meta
                            .as_ref()
                            .map(|m| m.title.clone())
                            .filter(|t| !t.trim().is_empty())
                            .unwrap_or_else(|| reference.title.clone());
                        let harness = meta.as_ref().map(|m| m.harness).unwrap_or(reference.harness);
                        ThreadReferenceExcerpt {
                            target_draft_key,
                            thread_id: target_tid,
                            uri: reference.canonical_uri(),
                            title: format!("{title} #{pinned_seq}"),
                            harness,
                            excerpt: item.content,
                            item_seq: Some(item.item_seq),
                            byte_len: item.byte_len,
                            truncated: item.truncated,
                            available: true,
                            unavailable_reason: None,
                        }
                    } else {
                        self.extract_thread_reference_excerpt(
                            target_draft_key,
                            &reference,
                            max_bytes,
                            now,
                        )
                    };
                    Ok(Some(CoreEvent::ThreadReferenceExcerptReady(excerpt)))
                } else {
                    let excerpt = self.extract_thread_reference_excerpt(
                        target_draft_key,
                        &reference,
                        max_bytes,
                        now,
                    );
                    Ok(Some(CoreEvent::ThreadReferenceExcerptReady(excerpt)))
                }
            }
            UiCommand::SetBackgroundHostMode { enabled } => self
                .db
                .set_background_host_mode(enabled, now)
                .map(|saved| Some(CoreEvent::BackgroundHostModeChanged { enabled: saved }))
                .map_err(|e| e.to_string()),
            UiCommand::UpdateLongSessionPolicy(policy) => self
                .db
                .set_long_session_policy(policy, now)
                .map(|saved| {
                    self.long_session_policy = saved.clone();
                    Some(CoreEvent::LongSessionPolicyUpdated(saved))
                })
                .map_err(|e| e.to_string()),
            UiCommand::SetThreadLongSessionEnabled { thread_id, enabled } => self
                .db
                .set_thread_long_session_enabled(&thread_id, enabled, now)
                .map(|enabled_list| {
                    self.long_session_enabled_threads = enabled_list.into_iter().collect();
                    if !enabled {
                        let emit_normal = self.long_session_states.get_mut(&thread_id).map(|st| {
                            let was_non_normal = !matches!(st.phase, LongSessionPhase::Normal);
                            st.pending_fact_snapshot = None;
                            st.auto_compacting = false;
                            st.phase = LongSessionPhase::Normal;
                            (was_non_normal, st.compaction_count)
                        });
                        self.thread_mailbox.remove_thread(&thread_id);
                        if let Some((true, compaction_count)) = emit_normal {
                            self.emit(CoreEvent::LongSessionPhaseUpdated {
                                thread_id: thread_id.clone(),
                                phase: LongSessionPhase::Normal,
                                compaction_count,
                            });
                        }
                    }
                    Some(CoreEvent::ThreadLongSessionEnabledUpdated { thread_id, enabled })
                })
                .map_err(|e| e.to_string()),
            UiCommand::SeamlessRelayThread { thread_id } => {
                if self.execute_seamless_session_relay(&thread_id, now) {
                    Ok(None)
                } else {
                    Err(format!(
                        "会话 '{thread_id}' 当前不可执行无感换棒（仅支持未归档且空闲的本地会话）"
                    ))
                }
            }
            UiCommand::LoadWorkspaceAgyCommands { workspace_id } => self
                .db
                .load_agy_workspace_commands(&workspace_id)
                .map(|commands| {
                    Some(CoreEvent::AgyCommandsUpdated {
                        workspace_id,
                        thread_id: None,
                        commands,
                    })
                })
                .map_err(|e| e.to_string()),
            UiCommand::UpsertSlashTemplate { template } => self
                .db
                .upsert_slash_template(template, now)
                .map(|templates| Some(CoreEvent::SlashTemplatesUpdated { templates }))
                .map_err(|e| e.to_string()),
            UiCommand::DeleteSlashTemplate { name } => self
                .db
                .delete_slash_template(&name, now)
                .map(|templates| Some(CoreEvent::SlashTemplatesUpdated { templates }))
                .map_err(|e| e.to_string()),
            UiCommand::SetHarnessDefaults {
                harness,
                model_id,
                thinking_level,
            } => self
                .db
                .set_harness_defaults(harness, model_id.as_deref(), thinking_level, now)
                .map(|defaults| Some(CoreEvent::HarnessDefaultsUpdated { defaults }))
                .map_err(|e| e.to_string()),
            UiCommand::SyncAllHarnessDefaults { defaults } => self
                .db
                .replace_all_harness_defaults(&defaults, now)
                .map(|defaults| Some(CoreEvent::HarnessDefaultsUpdated { defaults }))
                .map_err(|e| e.to_string()),
            UiCommand::LoadMentionPinnedMessages {
                workspace_id,
                active_thread_id,
                limit,
            } => self
                .db
                .list_recent_pinnable_messages(
                    workspace_id.as_deref(),
                    active_thread_id.as_deref(),
                    limit,
                )
                .map(|messages| {
                    Some(CoreEvent::MentionPinnedMessagesLoaded {
                        workspace_id,
                        messages,
                    })
                })
                .map_err(|e| e.to_string()),
            UiCommand::GetLocalHostIdentity => Ok(Some(CoreEvent::LocalHostIdentityLoaded(
                self.host_identity.summary(),
            ))),
            UiCommand::GeneratePairingCode {
                display_name,
                endpoints,
                relay_url,
                ttl_ms,
            } => {
                let effective_endpoints = if !endpoints.is_empty() {
                    endpoints
                } else if self.peer_disable_direct_for_test {
                    Vec::new()
                } else if let Some(addr) = self.peer_shared.server_addr() {
                    vec![addr.to_string()]
                } else {
                    discover_local_interface_tailnet_ips()
                        .into_iter()
                        .take(2)
                        .map(|ip| match ip {
                            std::net::IpAddr::V4(v4) => format!("{v4}:41234"),
                            std::net::IpAddr::V6(v6) => format!("[{v6}]:41234"),
                        })
                        .collect()
                };
                let effective_relay = relay_url
                    .map(|u| u.trim().to_string())
                    .filter(|u| !u.is_empty())
                    .or_else(|| self.peer_relay_url.clone());
                self.pairing_nonces
                    .issue_pairing_code(
                        &self.host_identity,
                        display_name,
                        effective_endpoints,
                        effective_relay,
                        ttl_ms,
                        now,
                    )
                    .map(|issued| Some(CoreEvent::PairingCodeGenerated(issued)))
                    .map_err(|e| e.to_string())
            }
            UiCommand::GeneratePermissionedPairingCode { draft, ttl_ms } => {
                let ttl = ttl_ms.unwrap_or(crate::peer::DEFAULT_PAIRING_TTL_MS);
                if ttl <= 0 || ttl > 24 * 60 * 60 * 1000 {
                    Err(format!(
                        "pairing ttl_ms must be between 1 and {}, got {ttl}",
                        24 * 60 * 60 * 1000
                    ))
                } else {
                    match crate::peer::validate_grant_draft(&draft)
                        .and_then(|validated| {
                            crate::peer::generate_pairing_v2_secret_hex()
                                .map(|secret| (validated, secret))
                        })
                        .map_err(|e| e.to_string())
                    {
                        Err(err) => Err(err),
                        Ok((validated, secret)) => {
                            let invite_id = self.next_notice_id("inv");
                            let secret_hash = crate::peer::hash_pairing_secret_hex(&secret);
                            let grant_digest = validated.digest_hex();
                            let expires_at_ms = now.saturating_add(ttl);
                            let effective_endpoints = if self.peer_disable_direct_for_test {
                                Vec::new()
                            } else if let Some(addr) = self.peer_shared.server_addr() {
                                vec![addr.to_string()]
                            } else {
                                discover_local_interface_tailnet_ips()
                                    .into_iter()
                                    .take(2)
                                    .map(|ip| match ip {
                                        std::net::IpAddr::V4(v4) => format!("{v4}:41234"),
                                        std::net::IpAddr::V6(v6) => format!("[{v6}]:41234"),
                                    })
                                    .collect()
                            };
                            let issuer_display_name = std::env::var("COMPUTERNAME")
                                .or_else(|_| std::env::var("HOSTNAME"))
                                .ok()
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| self.host_identity.host_id().to_string());
                            let create_params = crate::store::CreatePeerInviteParams {
                                invite_id: invite_id.clone(),
                                secret_hash,
                                issuer_host_id: self.host_identity.host_id().to_string(),
                                issuer_fp: self.host_identity.cert_sha256().to_string(),
                                draft: validated.clone(),
                                grant_digest: grant_digest.clone(),
                                expires_at_ms,
                            };
                            match self.db.create_peer_invite(&create_params, now) {
                                Err(e) => Err(e.to_string()),
                                Ok(_) => {
                                    let payload = crate::peer::PairingV2Payload {
                                        version: crate::peer::PAIRING_V2_VERSION,
                                        invite_id: invite_id.clone(),
                                        secret,
                                        issuer_host_id: self.host_identity.host_id().to_string(),
                                        issuer_display_name,
                                        issuer_fp: self.host_identity.cert_sha256().to_string(),
                                        endpoints: effective_endpoints,
                                        relay_url: self.peer_relay_url.clone(),
                                        expires_at_ms,
                                        summary: crate::peer::PairingV2Summary::from_draft(
                                            &validated,
                                        ),
                                        grant_digest: grant_digest.clone(),
                                    };
                                    crate::peer::encode_pairing_v2_code(&payload)
                                        .map(|code| {
                                            Some(CoreEvent::PermissionedPairingCodeGenerated {
                                                invite_id,
                                                code,
                                                expires_at_ms,
                                                grant_digest,
                                            })
                                        })
                                        .map_err(|e| e.to_string())
                                }
                            }
                        }
                    }
                }
            }
            UiCommand::CancelPeerInvite { invite_id } => self
                .db
                .cancel_peer_invite(&invite_id, now)
                .map(|cancelled| {
                    Some(CoreEvent::PeerInviteCancelled {
                        invite_id,
                        cancelled,
                    })
                })
                .map_err(|e| e.to_string()),
            UiCommand::UpdatePeerGrant {
                peer_id,
                expected_version,
                draft,
            } => match self
                .db
                .upsert_peer_grant_with_version(&peer_id, expected_version, &draft, now)
            {
                Err(e) => Err(e.to_string()),
                Ok(grant) => {
                    if !grant.has_capability(crate::peer::PeerCapabilityKind::Watch) {
                        for subs in self.remote_watch_subscribers.values_mut() {
                            subs.retain(|s| s.caller_host_id != grant.peer_id);
                        }
                    } else {
                        for (tid, subs) in self.remote_watch_subscribers.iter_mut() {
                            let allowed = self
                                .db
                                .get_thread_metadata(tid, now)
                                .ok()
                                .flatten()
                                .and_then(|meta| {
                                    self.db
                                        .resolve_authorized_shared_workspace_for_project(
                                            &meta.workspace_id,
                                        )
                                        .ok()
                                        .flatten()
                                        .map(|ws| (meta, ws))
                                })
                                .is_some_and(|(meta, ws)| {
                                    grant.allows_workspace(&ws.shared_workspace_id)
                                        && grant.allows_harness_and_model(
                                            meta.harness,
                                            meta.model_id.as_deref(),
                                        )
                                });
                            if !allowed {
                                subs.retain(|s| s.caller_host_id != grant.peer_id);
                            }
                        }
                    }
                    self.remote_watch_subscribers
                        .retain(|_, subs| !subs.is_empty());
                    Ok(Some(CoreEvent::PeerGrantUpdated { grant }))
                }
            },
            UiCommand::RevokePeerGrant { peer_id } => match self.db.revoke_peer_grant(&peer_id, now)
            {
                Err(e) => Err(e.to_string()),
                Ok(false) => Err(format!("peer grant for '{peer_id}' not found")),
                Ok(true) => {
                    for subs in self.remote_watch_subscribers.values_mut() {
                        subs.retain(|s| s.caller_host_id != peer_id);
                    }
                    self.remote_watch_subscribers
                        .retain(|_, subs| !subs.is_empty());
                    Ok(Some(CoreEvent::PeerGrantRevoked { peer_id }))
                }
            },
            UiCommand::ListPeerGrants => self
                .db
                .list_peer_grants()
                .map(|grants| Some(CoreEvent::PeerGrantsLoaded { grants }))
                .map_err(|e| e.to_string()),
            UiCommand::ConsumePairingCode { code } => consume_peer_pairing_code_into_db(
                &mut self.db,
                self.host_identity.host_id(),
                &code,
                &self.pairing_nonces,
                now,
            )
            .and_then(|peer| {
                let _ = self.peer_trust_store.sync_from_db(&self.db)?;
                let peers = self.db.list_paired_peers(true)?;
                Ok(Some(CoreEvent::PeerPaired { peer, peers }))
            })
            .map_err(|e| e.to_string()),
            UiCommand::ListPairedPeers { include_revoked } => self
                .db
                .list_paired_peers(include_revoked)
                .map(|peers| Some(CoreEvent::PairedPeersLoaded(peers)))
                .map_err(|e| e.to_string()),
            UiCommand::SetPairedPeerRevoked { host_id, revoked } => self
                .db
                .set_paired_peer_revoked(&host_id, revoked, now)
                .map_err(|e| e.to_string())
                .and_then(|updated| {
                    if !updated {
                        return Err(format!("paired peer '{host_id}' not found"));
                    }
                    self.peer_trust_store
                        .sync_from_db(&self.db)
                        .map_err(|e| e.to_string())?;
                    let peers = self
                        .db
                        .list_paired_peers(true)
                        .map_err(|e| e.to_string())?;
                    Ok(Some(CoreEvent::PairedPeerRevocationUpdated {
                        host_id,
                        revoked,
                        peers,
                    }))
                }),
            UiCommand::RemovePairedPeer { host_id } => self
                .db
                .remove_paired_peer(&host_id)
                .map_err(|e| e.to_string())
                .and_then(|removed| {
                    if !removed {
                        return Err(format!("paired peer '{host_id}' not found"));
                    }
                    self.peer_trust_store
                        .sync_from_db(&self.db)
                        .map_err(|e| e.to_string())?;
                    self.peer_shared.clear_peer_active_transport(&host_id);
                    self.remote_views.clear_host_threads_page(&host_id);
                    if self
                        .remote_views
                        .active_view()
                        .is_some_and(|v| v.host_id == host_id)
                    {
                        self.close_active_remote_thread_view();
                    }
                    let peers = self
                        .db
                        .list_paired_peers(true)
                        .map_err(|e| e.to_string())?;
                    Ok(Some(CoreEvent::PairedPeerRemoved { host_id, peers }))
                }),
            UiCommand::SetSharedWorkspaceEnabled {
                project_id,
                shared_workspace_id,
                enabled,
            } => match self.db.upsert_shared_workspace(
                &project_id,
                shared_workspace_id.as_deref(),
                enabled,
                now,
            ) {
                Err(e) => Err(e.to_string()),
                Ok(workspace) => {
                    if !workspace.enabled {
                        self.remote_watch_subscribers.retain(|tid, _| {
                            self.db
                                .get_thread_metadata(tid, now)
                                .ok()
                                .flatten()
                                .is_none_or(|meta| meta.workspace_id != project_id)
                        });
                    }
                    self.db
                        .list_shared_workspaces(false)
                        .map(|workspaces| {
                            Some(CoreEvent::SharedWorkspaceUpdated {
                                workspace,
                                workspaces,
                            })
                        })
                        .map_err(|e| e.to_string())
                }
            },
            UiCommand::ListSharedWorkspaces { only_enabled } => self
                .db
                .list_shared_workspaces(only_enabled)
                .map(|workspaces| Some(CoreEvent::SharedWorkspacesLoaded(workspaces)))
                .map_err(|e| e.to_string()),
            UiCommand::StartPeerServer {
                addr,
                allow_loopback_for_test,
            } => self
                .start_peer_server(addr, allow_loopback_for_test)
                .map(|bound| {
                    Some(CoreEvent::PeerServerStarted {
                        host_id: self.host_identity.host_id().to_string(),
                        listen_addr: bound.to_string(),
                    })
                })
                .map_err(|e| e.to_string()),
            UiCommand::StopPeerServer => {
                self.stop_peer_server();
                Ok(None)
            }
            UiCommand::SetPeerRelayUrl { relay_url } => self
                .db
                .set_peer_relay_url(relay_url.as_deref(), now)
                .map_err(|e| e.to_string())
                .and_then(|saved| {
                    self.peer_relay_url = saved.clone();
                    self.start_or_update_relay_registration()
                        .map_err(|e| e.to_string())?;
                    Ok(Some(CoreEvent::PeerRelayConfigUpdated { relay_url: saved }))
                }),
            UiCommand::LoadRemoteHostThreads {
                host_id,
                shared_workspace_id,
                search,
                cursor,
                limit,
            } => {
                self.dispatch_load_remote_host_threads(
                    &host_id,
                    shared_workspace_id,
                    search,
                    cursor,
                    limit,
                );
                Ok(None)
            }
            UiCommand::OpenRemoteThread {
                host_id,
                thread_id,
                shared_workspace_id,
                tail_limit,
                stream_queue_capacity,
            } => {
                self.dispatch_open_remote_thread(
                    &host_id,
                    &thread_id,
                    shared_workspace_id,
                    tail_limit,
                    stream_queue_capacity,
                );
                Ok(None)
            }
            UiCommand::CreateRemoteThread {
                host_id,
                shared_workspace_id,
                harness,
                model_id,
                thinking_level,
                first_prompt,
                annotations,
            } => {
                self.dispatch_create_remote_thread(
                    &host_id,
                    &shared_workspace_id,
                    harness,
                    model_id,
                    thinking_level,
                    first_prompt,
                    annotations,
                );
                Ok(None)
            }
            UiCommand::StopRemoteThread { host_id, thread_id } => {
                self.dispatch_stop_remote_thread(&host_id, &thread_id);
                Ok(None)
            }
            UiCommand::LoadRemoteCapabilities {
                host_id,
                shared_workspace_id,
            } => {
                self.dispatch_load_remote_capabilities(&host_id, shared_workspace_id);
                Ok(None)
            }
            UiCommand::UpdateRemoteThreadConfig {
                host_id,
                thread_id,
                shared_workspace_id,
                model_id,
                thinking_level,
            } => {
                self.dispatch_update_remote_thread_config(
                    &host_id,
                    &thread_id,
                    shared_workspace_id,
                    model_id,
                    thinking_level,
                );
                Ok(None)
            }
            UiCommand::LoadRemoteTranscriptPage {
                host_id,
                thread_id,
                shared_workspace_id,
                before_seq,
                after_seq,
                limit,
            } => {
                self.dispatch_load_remote_transcript_page(
                    &host_id,
                    &thread_id,
                    shared_workspace_id,
                    before_seq,
                    after_seq,
                    limit,
                );
                Ok(None)
            }
            UiCommand::LoadRemoteWorkspaceDir {
                host_id,
                shared_workspace_id,
                relative_path,
            } => {
                self.dispatch_load_remote_workspace_dir(
                    &host_id,
                    &shared_workspace_id,
                    relative_path,
                );
                Ok(None)
            }
            UiCommand::ReadRemoteWorkspaceFile {
                host_id,
                shared_workspace_id,
                relative_path,
            } => {
                self.dispatch_read_remote_workspace_file(
                    &host_id,
                    &shared_workspace_id,
                    &relative_path,
                );
                Ok(None)
            }
            UiCommand::LoadRemoteThreadChanges {
                host_id,
                thread_id,
                shared_workspace_id,
            } => {
                self.dispatch_load_remote_thread_changes(&host_id, &thread_id, shared_workspace_id);
                Ok(None)
            }
            UiCommand::CloseRemoteThread => {
                self.close_active_remote_thread_view();
                Ok(None)
            }
            UiCommand::SendRemoteThreadPrompt {
                host_id,
                thread_id,
                shared_workspace_id,
                content,
                references,
                draft_key,
                draft_version,
            } => {
                let has_persisted_images = self
                    .db
                    .list_draft_attachments(&draft_key)
                    .map(|imgs| !imgs.is_empty())
                    .unwrap_or(false);
                if has_persisted_images {
                    self.emit(CoreEvent::Error {
                        operation: format!("SendRemoteThreadPrompt({host_id}/{thread_id})"),
                        message: "跨电脑远端会话不支持发送图片附件，已拒绝发送（绝不丢图降级为纯文本）"
                            .to_string(),
                    });
                    return;
                }
                self.dispatch_send_remote_thread_prompt(
                    &host_id,
                    &thread_id,
                    shared_workspace_id,
                    content,
                    references,
                    Vec::new(),
                    draft_key,
                    draft_version,
                );
                Ok(None)
            }
            UiCommand::SendRemoteAnnotatedPrompt {
                host_id,
                thread_id,
                shared_workspace_id,
                content,
                references,
                annotations,
                draft_key,
                draft_version,
            } => {
                let has_persisted_images = self
                    .db
                    .list_draft_attachments(&draft_key)
                    .map(|imgs| !imgs.is_empty())
                    .unwrap_or(false);
                if has_persisted_images {
                    self.emit(CoreEvent::Error {
                        operation: format!("SendRemoteThreadPrompt({host_id}/{thread_id})"),
                        message: "跨电脑远端会话不支持发送图片附件，已拒绝发送（绝不丢图降级为纯文本）"
                            .to_string(),
                    });
                    return;
                }
                self.dispatch_send_remote_thread_prompt(
                    &host_id,
                    &thread_id,
                    shared_workspace_id,
                    content,
                    references,
                    annotations,
                    draft_key,
                    draft_version,
                );
                Ok(None)
            }
            UiCommand::SendRemoteMediaPrompt {
                host_id,
                thread_id,
                shared_workspace_id,
                content,
                references,
                annotations,
                images,
                draft_key,
                draft_version,
            } => {
                if !images.is_empty() {
                    self.emit(CoreEvent::Error {
                        operation: format!("SendRemoteThreadPrompt({host_id}/{thread_id})"),
                        message: "跨电脑远端会话不支持发送图片附件，已拒绝发送（绝不丢图降级为纯文本）"
                            .to_string(),
                    });
                    return;
                }
                self.dispatch_send_remote_thread_prompt(
                    &host_id,
                    &thread_id,
                    shared_workspace_id,
                    content,
                    references,
                    annotations,
                    draft_key,
                    draft_version,
                );
                Ok(None)
            }
            UiCommand::ResolveRemoteInteraction {
                host_id,
                thread_id,
                shared_workspace_id,
                interaction_id,
                action,
            } => {
                self.dispatch_resolve_remote_interaction(
                    &host_id,
                    &thread_id,
                    shared_workspace_id,
                    &interaction_id,
                    action,
                );
                Ok(None)
            }
            UiCommand::ReconcileRemoteDelegations { host_id } => {
                self.dispatch_reconcile_remote_delegations(&host_id, now);
                Ok(None)
            }
            UiCommand::ForkThread {
                source_thread_id,
                fork_from_item_seq,
                fork_from_item_id,
                remote_host_id,
            } => self.handle_fork_thread(
                source_thread_id,
                fork_from_item_seq,
                fork_from_item_id,
                remote_host_id,
                now,
            ),
            UiCommand::RenameThread { thread_id, title } => {
                match self.db.rename_thread(&thread_id, &title, now) {
                    Ok(Some(final_title)) => {
                        if let Ok(Some(meta)) = self.db.get_thread_metadata(&thread_id, now)
                            && meta.harness == HarnessKind::Codex
                        {
                            let _ = self.best_effort_codex_rename_thread(
                                meta.native_session_id.as_deref(),
                                &final_title,
                            );
                        }
                        Ok(Some(CoreEvent::ThreadTitleUpdated {
                            thread_id,
                            title: final_title,
                        }))
                    }
                    Ok(None) => Err(format!("thread '{thread_id}' not found")),
                    Err(e) => Err(e.to_string()),
                }
            }
            UiCommand::CountThreadDescendants { thread_id } => self
                .db
                .count_active_descendant_threads(&thread_id)
                .map(|active_descendant_count| {
                    Some(CoreEvent::ThreadDescendantCount {
                        thread_id,
                        active_descendant_count,
                    })
                })
                .map_err(|e| e.to_string()),
            UiCommand::ArchiveThread { thread_id } => {
                if self
                    .db
                    .get_thread_metadata(&thread_id, now)
                    .ok()
                    .flatten()
                    .is_some()
                {
                    let mut pre_ids = vec![thread_id.clone()];
                    if let Ok(desc) = self.db.collect_descendant_thread_ids(&thread_id) {
                        pre_ids.extend(desc);
                    }
                    for tid in &pre_ids {
                        let _ = self.settle_thread_pending_interactions(
                            tid,
                            "会话已归档，待确认项已自动结清",
                            now,
                        );
                    }
                }
                match self.db.archive_thread_cascade(&thread_id, now) {
                    Ok(subtree_metas) => {
                        let archived_thread_ids: Vec<String> =
                            subtree_metas.iter().map(|m| m.id.clone()).collect();
                        let mut native_archive_synced_count = 0usize;
                        for meta in &subtree_metas {
                            self.thread_mailbox.remove_thread(&meta.id);
                            self.long_session_states.remove(&meta.id);
                            if self.long_session_enabled_threads.remove(&meta.id) {
                                let _ = self.db.set_thread_long_session_enabled(&meta.id, false, now);
                            }
                            self.record_delegation_terminal_for_child(
                                &meta.id,
                                DelegationPhase::Cancelled,
                                Some("会话已归档"),
                                now,
                            );
                            let _ = cancel_undelivered_watches_for_target(
                                &mut self.db,
                                &meta.id,
                                "目标会话已归档",
                                now,
                            );
                            let synced = match meta.harness {
                                HarnessKind::Codex => self.best_effort_codex_archive_thread(
                                    &meta.id,
                                    meta.native_session_id.as_deref(),
                                    now,
                                ),
                                HarnessKind::Agy => {
                                    self.best_effort_agy_archive_thread(&meta.id, now)
                                }
                                HarnessKind::Pi => {
                                    self.best_effort_pi_archive_thread(&meta.id, now)
                                }
                            };
                            if synced {
                                native_archive_synced_count += 1;
                            }
                        }
                        let archived_threads = self
                            .db
                            .list_archived_threads(now)
                            .unwrap_or_default();
                        Ok(Some(CoreEvent::ThreadArchived {
                            root_thread_id: thread_id,
                            archived_thread_ids,
                            archived_threads,
                            native_archive_synced_count,
                        }))
                    }
                    Err(e) => Err(e.to_string()),
                }
            }
            UiCommand::UnarchiveThread {
                thread_id,
                include_descendants,
            } => match self
                .db
                .unarchive_thread(&thread_id, include_descendants, now)
            {
                Ok(restored_threads) => {
                    for meta in &restored_threads {
                        if meta.harness == HarnessKind::Codex {
                            let _ = self.best_effort_codex_unarchive_thread(
                                meta.native_session_id.as_deref(),
                            );
                        }
                    }
                    let archived_threads = self
                        .db
                        .list_archived_threads(now)
                        .unwrap_or_default();
                    Ok(Some(CoreEvent::ThreadUnarchived {
                        root_thread_id: thread_id,
                        restored_threads,
                        archived_threads,
                    }))
                }
                Err(e) => Err(e.to_string()),
            },
            UiCommand::ListArchivedThreads => self
                .db
                .list_archived_threads(now)
                .map(|list| Some(CoreEvent::ArchivedThreadsLoaded(list)))
                .map_err(|e| e.to_string()),
            UiCommand::PurgeAllArchivedThreads => self
                .db
                .purge_all_archived_threads()
                .and_then(|deleted_count| {
                    let archived_threads = self.db.list_archived_threads(now)?;
                    Ok(Some(CoreEvent::ArchivedThreadsPurged {
                        deleted_count,
                        archived_threads,
                    }))
                })
                .map_err(|e| e.to_string()),
            UiCommand::ScanLocalSessions { roots } => {
                match self.db.list_imported_native_session_map() {
                    Ok(existing_map) => {
                        self.local_session_workers.retain(|h| !h.is_finished());
                        let result_tx = self.async_result_tx.clone();
                        let cancel = self.local_session_cancel.clone();
                        let spawn_res = thread::Builder::new()
                            .name("local-session-scan".to_string())
                            .spawn(move || {
                                if cancel.load(Ordering::Acquire) {
                                    return;
                                }
                                let summary = crate::harness::local_sessions::scan_local_sessions(
                                    roots.as_ref(),
                                    &existing_map,
                                    now,
                                );
                                let _ = send_async_result_cancellable(
                                    &result_tx,
                                    &cancel,
                                    WorkerAsyncResult::LocalSessionsScanned(summary),
                                );
                            });
                        match spawn_res {
                            Ok(handle) => {
                                self.local_session_workers.push(handle);
                                Ok(None)
                            }
                            Err(err) => Err(format!("启动本地会话扫描线程失败：{err}")),
                        }
                    }
                    Err(e) => Err(e.to_string()),
                }
            }
            UiCommand::ImportLocalSessions { items, roots } => {
                if items.is_empty() {
                    let mut outcome = crate::model::LocalSessionImportOutcome::default();
                    outcome.workspaces = self.db.list_projects(now).unwrap_or_default();
                    return self.emit(CoreEvent::LocalSessionsImported(outcome));
                }
                let existing_map = match self.db.list_imported_native_session_map() {
                    Ok(m) => m,
                    Err(e) => {
                        return self.emit(CoreEvent::Error {
                            operation: op.to_string(),
                            message: e.to_string(),
                        });
                    }
                };
                self.local_session_workers.retain(|h| !h.is_finished());
                self.next_local_import_batch_id = self.next_local_import_batch_id.saturating_add(1);
                let batch_id = self.next_local_import_batch_id;
                let total_items = items.len();
                let result_tx = self.async_result_tx.clone();
                let cancel = self.local_session_cancel.clone();
                let spawn_res = thread::Builder::new()
                    .name("local-session-import-parse".to_string())
                    .spawn(move || {
                        for item in items {
                            if cancel.load(Ordering::Acquire) {
                                break;
                            }
                            let key = (item.harness, item.external_session_id.trim().to_string());
                            let item_result =
                                if !key.1.is_empty() && existing_map.contains_key(&key) {
                                    LocalSessionPreparedItem::Duplicate
                                } else {
                                    match crate::harness::local_sessions::load_local_session_transcript(
                                        &item,
                                        roots.as_ref(),
                                    ) {
                                        Ok(transcript_items) => {
                                            LocalSessionPreparedItem::Ready(item, transcript_items)
                                        }
                                        Err(err) => LocalSessionPreparedItem::Failed(format!(
                                            "{} ({}): 读取/校验历史失败: {err}",
                                            item.title, item.external_session_id
                                        )),
                                    }
                                };
                            if !send_async_result_cancellable(
                                &result_tx,
                                &cancel,
                                WorkerAsyncResult::LocalSessionImportItemReady {
                                    batch_id,
                                    item_result,
                                },
                            ) {
                                break;
                            }
                        }
                    });
                match spawn_res {
                    Ok(handle) => {
                        self.active_local_imports.insert(
                            batch_id,
                            LocalImportBatchState {
                                remaining: total_items,
                                outcome: crate::model::LocalSessionImportOutcome::default(),
                            },
                        );
                        self.local_session_workers.push(handle);
                        Ok(None)
                    }
                    Err(err) => Err(format!("启动本地会话导入解析线程失败：{err}")),
                }
            }
            UiCommand::RefreshAgyQuota { force } => {
                self.trigger_agy_quota_refresh(force);
                Ok(None)
            }
            UiCommand::SetWatchdogConfig { config } => {
                self.set_watchdog_config(config);
                Ok(None)
            }
            UiCommand::DismissWatchdogAlert { thread_id } => {
                self.dismiss_watchdog_alert(&thread_id);
                Ok(None)
            }
            UiCommand::AskBtwSideExplain {
                request_id,
                thread_id,
                workspace_path,
                harness,
                model_id,
                prompt,
            } => {
                self.handle_ask_btw_side_explain(
                    request_id,
                    thread_id,
                    workspace_path,
                    harness,
                    model_id,
                    prompt,
                );
                Ok(None)
            }
            UiCommand::CancelBtwSideExplain { request_id } => {
                self.handle_cancel_btw_side_explain(request_id);
                Ok(None)
            }
            UiCommand::SubmitPrompt { .. }
            | UiCommand::SubmitAnnotatedPrompt { .. }
            | UiCommand::SubmitMediaPrompt { .. }
            | UiCommand::StopTurn { .. }
            | UiCommand::ResolveApproval { .. }
            | UiCommand::ResolveApprovalForSession { .. }
            | UiCommand::ResolveQuestion { .. }
            | UiCommand::ResolveMultiQuestion { .. }
            | UiCommand::CancelQuestion { .. }
            | UiCommand::MarkChangesRead { .. }
            | UiCommand::RefreshModels { .. }
            | UiCommand::SampleMemoryTelemetry
            | UiCommand::ReclaimIdleProcess { .. }
            | UiCommand::PreparePiSession { .. }
            | UiCommand::SetAgySessionMode { .. }
            | UiCommand::SetThreadPermissionMode { .. }
            | UiCommand::StageNewCodexThreadPermission { .. }
            | UiCommand::EditAndRerunAgyMessage { .. }
            | UiCommand::CheckDisconnectRecovery { .. }
            | UiCommand::ConfirmDisconnectRetry { .. }
            | UiCommand::DismissDisconnectRetry { .. }
            | UiCommand::Shutdown => Ok(None),
        };

        match result {
            Ok(Some(event)) => self.emit(event),
            Ok(None) => {}
            Err(message) => self.emit(CoreEvent::Error {
                operation: op.to_string(),
                message,
            }),
        }
    }

    fn emit_thread_prompt_anchors(&self, thread_id: &str) -> Result<(), String> {
        let anchors = self
            .db
            .list_thread_user_prompt_anchors(thread_id)
            .map_err(|e| e.to_string())?;
        self.emit(CoreEvent::ThreadPromptAnchorsLoaded {
            thread_id: thread_id.to_string(),
            anchors,
        });
        Ok(())
    }

    fn handle_select_thread_command(
        &mut self,
        thread_id: String,
        target_seq: Option<i64>,
        tail_limit: usize,
        now: i64,
    ) -> Result<Option<CoreEvent>, String> {
        self.close_active_remote_thread_view();
        match self.db.get_thread_metadata(&thread_id, now) {
            Ok(Some(mut thread)) => {
                if let Ok(Some(session_file)) = self.db.get_thread_native_session_file(&thread_id) {
                    self.emit(CoreEvent::NativeSessionFileUpdated {
                        thread_id: thread_id.clone(),
                        native_session_file: Some(session_file),
                    });
                }
                if thread.harness == HarnessKind::Agy
                    && let Some(confirmed_mode) = self
                        .agy_current_modes
                        .get(&thread_id)
                        .cloned()
                        .or_else(|| thread.permission_mode.clone())
                {
                    self.emit(CoreEvent::SessionModeUpdated {
                        thread_id: thread_id.clone(),
                        mode_id: confirmed_mode,
                    });
                } else if thread.harness == HarnessKind::Codex
                    && let Some(codex_mode) = thread
                        .permission_mode
                        .as_deref()
                        .and_then(crate::model::normalize_codex_permission_mode)
                {
                    self.emit(CoreEvent::SessionModeUpdated {
                        thread_id: thread_id.clone(),
                        mode_id: codex_mode,
                    });
                }
                let persisted_usage = self
                    .db
                    .load_thread_usage_metrics(&thread_id)
                    .ok()
                    .flatten();
                let mut pending_agy_usage_obs: Option<AgyTurnObservation> = None;
                let mut should_refresh_agy_quota = false;
                if thread.harness == HarnessKind::Agy {
                    pending_agy_usage_obs = Some(AgyTurnObservation {
                        active_model_id: thread.model_id.clone(),
                        acp_context_used: thread.turn_metrics.context_used_tokens,
                        acp_context_window: thread.turn_metrics.context_window_tokens,
                        prompt_usage: None,
                        host_ttft_ms: None,
                        host_stream_duration_ms: None,
                        turn_duration_ms: None,
                        previous_usage: persisted_usage.clone(),
                        is_turn_completion: false,
                    });
                    should_refresh_agy_quota = true;
                }
                let page_res = match target_seq {
                    Some(seq) => self
                        .db
                        .load_transcript_window_covering_seq(&thread_id, seq, tail_limit),
                    None => self.db.load_transcript_tail_to_latest_user(
                        &thread_id,
                        tail_limit,
                        MAX_INITIAL_USER_BACKFILL_ITEMS,
                    ),
                };
                page_res
                    .and_then(|tail_page| {
                        let draft = self.db.load_draft(Some(&thread_id))?;
                        thread.turn_changes = self.db.load_thread_turn_changes(&thread_id)?;
                        self.emit(CoreEvent::ThreadSelected {
                            thread,
                            tail_page,
                            draft,
                            usage: persisted_usage,
                        });
                        if let Some(obs) = pending_agy_usage_obs {
                            self.schedule_agy_usage_collect(&thread_id, obs, now);
                        }
                        if should_refresh_agy_quota {
                            self.trigger_agy_quota_refresh(false);
                        }
                        Ok(None)
                    })
                    .map_err(|e| e.to_string())
            }
            Ok(None) => Err(format!("thread '{thread_id}' not found")),
            Err(e) => Err(e.to_string()),
        }
    }
}
