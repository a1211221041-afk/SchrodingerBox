//! Pi client lifecycle, catalog/session preparation, prompt dispatch, disconnect handling, and event stream processing.

use super::*;
use crate::harness::pi::{
    PI_IDLE_CHECK_MAX_RETRIES, PI_IDLE_CHECK_RETRY_DELAY, PI_NOT_SIGNED_IN_PREFIX,
    PiContextUsage, PiIdleCheckOutcome, PiSessionState, PiSettlingTurn,
};

impl CoreWorker {
    pub(super) fn next_pi_turn_token(&mut self) -> u64 {
        self.next_pi_turn_token = self.next_pi_turn_token.saturating_add(1);
        self.next_pi_turn_token
    }

    pub(super) fn touch_pi_activity(&mut self, local_tid: &str) {
        if self.pi_clients.contains_key(local_tid) {
            self.pi_last_activity_at
                .insert(local_tid.to_string(), Instant::now());
        }
        self.pi_auto_reclaim_blocked_kinds.remove(local_tid);
    }

    pub(super) fn is_stale_pi_stream_event(&self, local_tid: &str) -> bool {
        let has_aborted = self
            .pi_aborted_turn_tokens
            .get(local_tid)
            .is_some_and(|q| !q.is_empty());
        if !has_aborted {
            return false;
        }
        // Before a newly submitted turn receives its own `AgentStart`, any streaming delta
        // arriving on stdout belongs to the previously aborted turn.
        self.active_pi_turns
            .get(local_tid)
            .is_none_or(|turn| !turn.agent_started)
    }

    /// Consumes a matching stale aborted-turn token if an arriving `AgentEnd` belongs to a
    /// previously stopped turn (`R-012`), protecting any newer `ActivePiTurn` from being removed.
    pub(super) fn consume_stale_pi_agent_end(&mut self, local_tid: &str) -> bool {
        let active_token_and_started = self
            .active_pi_turns
            .get(local_tid)
            .map(|t| (t.turn_token, t.agent_started));
        let Some(queue) = self.pi_aborted_turn_tokens.get_mut(local_tid) else {
            return false;
        };
        let Some(&(old_token, had_started)) = queue.front() else {
            return false;
        };
        let is_stale = match active_token_and_started {
            None => true,
            Some((active_token, active_started)) => {
                active_token > old_token && (!active_started || had_started)
            }
        };
        if is_stale {
            let _ = queue.pop_front();
            if queue.is_empty() {
                self.pi_aborted_turn_tokens.remove(local_tid);
            }
            true
        } else {
            false
        }
    }

    pub(super) fn shutdown_all_pi(&mut self) {
        self.session_credentials.revoke_for_harness(HarnessKind::Pi);
        let rxs = std::mem::take(&mut self.pi_reclaim_done_rxs);
        for (_, rx) in rxs {
            let _ = rx.recv_timeout(Duration::from_secs(4));
        }
        let workers = std::mem::take(&mut self.pi_reclaim_workers);
        for (_, handle) in workers {
            let _ = handle.join();
        }
        let clients = std::mem::take(&mut self.pi_clients);
        for (_, mut client) in clients {
            let _ = client.shutdown(Duration::from_secs(3));
        }
        for queue in self.pi_lifecycles.values_mut() {
            queue.finish_reclaim();
            queue.mark_stopped();
        }
        let active_pi_tids: Vec<String> = self.active_pi_turns.keys().cloned().collect();
        self.pi_lifecycles.clear();
        self.pi_last_activity_at.clear();
        self.pi_auto_reclaim_blocked_kinds.clear();
        self.pi_compacting_threads.clear();
        self.pi_aborted_turn_tokens.clear();
        self.active_pi_turns.clear();
        self.pending_pi_interactions.clear();
        for tid in active_pi_tids {
            self.clear_child_turn_activity(&tid);
        }
    }

    pub(super) fn refresh_pi_catalog_from(&mut self, client: &PiClient) {
        if let Ok(raw_models) = client.get_available_models()
            && !raw_models.is_empty()
        {
            self.pi_catalog = raw_models.clone();
            let models: Vec<ModelOption> = raw_models
                .into_iter()
                .map(|m| m.to_model_option())
                .collect();
            self.emit(CoreEvent::ModelsLoaded {
                harness: HarnessKind::Pi,
                models,
            });
        }
        if let Ok(Some(raw_levels)) = client.get_available_thinking_levels() {
            let mut levels = Vec::new();
            for raw in raw_levels {
                if let Some(lvl) = thinking_level_from_pi(&raw)
                    && !levels.contains(&lvl)
                {
                    levels.push(lvl);
                }
            }
            if !levels.is_empty() {
                self.pi_thinking_levels = levels.clone();
                self.emit(CoreEvent::ThinkingLevelsLoaded {
                    harness: HarnessKind::Pi,
                    levels,
                });
            }
        }
    }

    pub(super) fn ensure_pi_client_for_thread(
        &mut self,
        local_tid: &str,
        workspace_id: &str,
        now: i64,
        resume_started_at: Option<Instant>,
    ) -> Result<PiEnsureOutcome, HarnessError> {
        if self.pi_clients.contains_key(local_tid) {
            self.touch_pi_activity(local_tid);
            return Ok(PiEnsureOutcome {
                cold_resumed: false,
                resumed_session_id: None,
                resume_latency_ms: None,
                empty_config_restored: false,
            });
        }
        if self
            .pi_lifecycles
            .get(local_tid)
            .is_some_and(ProcessLifecycleQueue::is_reclaiming)
        {
            return Err(HarnessError::new(
                "Pi 空闲回收正在进行中，等待旧进程完全退出后再操作",
            ));
        }
        let Some(ref factory) = self.pi_factory else {
            return Err(HarnessError::new("Pi RPC 适配器未启用"));
        };
        let saved_meta = self.db.get_thread_metadata(local_tid, now).ok().flatten();
        let saved_native_session_id = saved_meta
            .as_ref()
            .and_then(|m| m.native_session_id.clone())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let cwd_str = self
            .db
            .get_thread_working_dir(local_tid)
            .ok()
            .flatten()
            .or_else(|| self.db.get_project_path(workspace_id).ok().flatten());
        let saved_session_file = self
            .db
            .get_thread_native_session_file(local_tid)
            .ok()
            .flatten();

        // M2-01 & M2-03: validate persisted native JSONL v3 session header (`type=="session"`,
        // `version==3`, `id == saved_native_session_id`, normalized `cwd` match) AND inspect
        // empty-session `model_change` / `thinking_level_change` entries BEFORE spawning Pi.
        // Pi 1.10.0 allocates a `sessionFile` path in `get_state` before writing to disk until
        // the first message persists; treat an absent file on disk as a legal unpersisted empty
        // session rather than failing with `os error 3`.
        let pre_inspection = if let Some(ref sf) = saved_session_file {
            let path = PathBuf::from(sf);
            if path.is_file() {
                let inspected = inspect_pi_session_file(
                    &path,
                    saved_native_session_id.as_deref(),
                    cwd_str.as_deref(),
                )
                .map_err(|err| HarnessError::new(format!("校验 Pi JSONL v3 会话文件失败：{err}")))?;
                Some((path, inspected))
            } else {
                None
            }
        } else {
            None
        };
        let is_cold_resume = pre_inspection.is_some();
        let expected_session_id = pre_inspection.as_ref().and_then(|(_, i)| {
            saved_native_session_id
                .as_deref()
                .or(Some(i.header.id.as_str()))
        });

        let session_env = self.build_session_control_env(local_tid, HarnessKind::Pi);
        let instructions = self.build_session_instructions_for_thread(local_tid, workspace_id);
        let req = PiSessionLaunchRequest {
            local_thread_id: local_tid.to_string(),
            cwd: cwd_str.as_deref().map(PathBuf::from),
            session_file: pre_inspection.as_ref().map(|(p, _)| p.clone()),
            append_system_prompt: Some(instructions),
            env: session_env,
        };
        let mut client = match factory(&req) {
            Ok(client) => client,
            Err(err) => {
                self.session_credentials
                    .revoke_for_thread(local_tid, Some(HarnessKind::Pi));
                return Err(err);
            }
        };
        let state = match client.get_state() {
            Ok(st) => st,
            Err(err) => {
                let _ = client.shutdown(Duration::from_secs(2));
                self.session_credentials
                    .revoke_for_thread(local_tid, Some(HarnessKind::Pi));
                return Err(err);
            }
        };

        // P-04: fail fast with a stable `[pi-not-signed-in]` diagnostic when Pi reports an
        // unauthenticated/unknown model provider instead of launching an unusable session.
        if state.is_not_signed_in() {
            let _ = client.shutdown(Duration::from_secs(2));
            self.session_credentials
                .revoke_for_thread(local_tid, Some(HarnessKind::Pi));
            return Err(HarnessError::new(format!(
                "{PI_NOT_SIGNED_IN_PREFIX} Pi 未登录或未配置可用模型提供方（model.provider 为 unknown 或空），请先完成模型提供方登录/配置后再试。"
            )));
        }

        // M2-03: strictly assert the live process `sessionId` matches SQLite's persisted
        // `native_session_id` (and JSONL v3 header `id`); terminate immediately on mismatch
        // rather than silently switching session identity.
        let returned_sid = state.session_id.trim();
        if let Some(expected_id) = expected_session_id {
            if returned_sid != expected_id {
                let _ = client.shutdown(Duration::from_secs(2));
                self.session_credentials
                    .revoke_for_thread(local_tid, Some(HarnessKind::Pi));
                return Err(HarnessError::new(format!(
                    "Pi 冷续原会话 ID 校验失败：期望 `{expected_id}`，进程实际返回 `{}`（已终止进程并拒绝切换会话身份）",
                    if returned_sid.is_empty() {
                        "<empty>"
                    } else {
                        returned_sid
                    }
                )));
            }
        } else if returned_sid.is_empty() {
            let _ = client.shutdown(Duration::from_secs(2));
            self.session_credentials
                .revoke_for_thread(local_tid, Some(HarnessKind::Pi));
            return Err(HarnessError::new("Pi 进程 get_state 返回了空的 sessionId"));
        }

        let native_sid = (!returned_sid.is_empty()).then(|| returned_sid.to_string());
        let native_file = state
            .session_file
            .clone()
            .filter(|s| !s.trim().is_empty())
            .filter(|s| std::path::Path::new(s).is_file())
            .or_else(|| saved_session_file.filter(|s| std::path::Path::new(s).is_file()));

        // If Pi reported a live sessionFile on disk, verify its JSONL v3 header (`id` + `cwd`).
        if let Some(ref sf) = native_file
            && PathBuf::from(sf).is_file()
            && let Err(err) = inspect_pi_session_file(
                PathBuf::from(sf).as_path(),
                native_sid.as_deref(),
                cwd_str.as_deref(),
            )
        {
            let _ = client.shutdown(Duration::from_secs(2));
            self.session_credentials
                .revoke_for_thread(local_tid, Some(HarnessKind::Pi));
            return Err(HarnessError::new(format!(
                "Pi 进程返回的会话文件未通过 JSONL v3 校验：{err}"
            )));
        }

        if self.pi_catalog.is_empty() {
            self.refresh_pi_catalog_from(&client);
        }

        // M2-03: empty (message-free) Pi sessions restart at global defaults in Pi; explicitly
        // restore persisted model & thinking level from JSONL v3 entries / SQLite metadata.
        let mut empty_config_restored = false;
        let is_empty_session = pre_inspection
            .as_ref()
            .is_some_and(|(_, i)| i.is_empty_session)
            && state.message_count.unwrap_or(0) == 0;
        if is_cold_resume && is_empty_session {
            let file_cfg = pre_inspection
                .as_ref()
                .and_then(|(_, i)| i.empty_config.as_ref());

            let desired_model: Option<(String, String)> = match file_cfg.and_then(|c| c.model.clone()) {
                Some(pair) => Some(pair),
                None => match saved_meta.as_ref().and_then(|m| m.model_id.as_deref()) {
                    Some(mid) => match split_pi_model_ref(mid, &self.pi_catalog) {
                        Some(pair) => Some(pair),
                        None => {
                            let _ = client.shutdown(Duration::from_secs(2));
                            self.session_credentials
                                .revoke_for_thread(local_tid, Some(HarnessKind::Pi));
                            return Err(HarnessError::new(format!(
                                "Pi 模型 '{}' 不在当前可用模型目录中",
                                mid.trim()
                            )));
                        }
                    },
                    None => None,
                },
            };
            let desired_thinking: Option<String> = file_cfg
                .and_then(|c| c.thinking_level.clone())
                .or_else(|| {
                    saved_meta
                        .as_ref()
                        .and_then(|m| m.thinking_level)
                        .map(|lvl| pi_thinking_level_str(lvl).to_string())
                });

            if let Some((ref provider, ref model_id)) = desired_model {
                let state_matches = state.model.as_ref().is_some_and(|m| {
                    m.provider.eq_ignore_ascii_case(provider)
                        && m.id.eq_ignore_ascii_case(model_id)
                });
                if !state_matches {
                    if let Err(err) = client.set_model(provider, model_id) {
                        let _ = client.shutdown(Duration::from_secs(2));
                        return Err(err);
                    }
                    empty_config_restored = true;
                }
            }
            if let Some(ref level_str) = desired_thinking {
                let state_matches = state
                    .thinking_level
                    .as_deref()
                    .is_some_and(|cur| cur.eq_ignore_ascii_case(level_str));
                if !state_matches {
                    if let Err(err) = client.set_thinking_level(level_str) {
                        let _ = client.shutdown(Duration::from_secs(2));
                        return Err(err);
                    }
                    empty_config_restored = true;
                }
            }

            let restored_model_ref = desired_model.as_ref().map(|(p, id)| {
                if p.trim().is_empty() || id.contains('/') {
                    id.clone()
                } else {
                    format!("{}/{}", p.trim(), id.trim())
                }
            });
            let restored_thinking = desired_thinking
                .as_deref()
                .and_then(thinking_level_from_pi);
            let db_model = saved_meta.as_ref().and_then(|m| m.model_id.as_deref());
            let db_thinking = saved_meta.as_ref().and_then(|m| m.thinking_level);
            if (restored_model_ref.is_some() && restored_model_ref.as_deref() != db_model)
                || (restored_thinking.is_some() && restored_thinking != db_thinking)
            {
                let final_model = restored_model_ref.or_else(|| db_model.map(str::to_string));
                let final_thinking = restored_thinking.or(db_thinking);
                if self
                    .db
                    .update_thread_config(local_tid, final_model.as_deref(), final_thinking, now)
                    .unwrap_or(false)
                {
                    self.emit(CoreEvent::ThreadConfigUpdated {
                        thread_id: local_tid.to_string(),
                        model_id: final_model,
                        thinking_level: final_thinking,
                    });
                }
            }
        }

        let resume_latency_ms = if is_cold_resume {
            Some(
                resume_started_at
                    .map(|started| started.elapsed().as_millis() as u64)
                    .unwrap_or(0),
            )
        } else {
            None
        };

        let _ = self.db.update_thread_native_session_with_file(
            local_tid,
            native_sid.as_deref(),
            native_file.as_deref(),
            now,
        );
        let _ = self.db.append_journal_event(
            Some(local_tid),
            "pi.session.bound",
            &serde_json::json!({
                "native_session_id": native_sid,
                "native_session_file": native_file,
                "cold_resumed": is_cold_resume,
                "empty_config_restored": empty_config_restored,
            })
            .to_string(),
            now,
        );
        self.emit(CoreEvent::NativeSessionUpdated {
            thread_id: local_tid.to_string(),
            native_session_id: native_sid.clone(),
        });
        self.emit(CoreEvent::NativeSessionFileUpdated {
            thread_id: local_tid.to_string(),
            native_session_file: native_file,
        });

        self.pi_clients.insert(local_tid.to_string(), client);
        self.pi_lifecycles
            .entry(local_tid.to_string())
            .or_default()
            .mark_active();
        self.touch_pi_activity(local_tid);
        self.sample_and_emit_memory();

        if is_cold_resume
            && let (Some(resumed_sid), Some(latency_ms)) = (&native_sid, resume_latency_ms)
        {
            self.last_pi_resume_latency_ms = Some(latency_ms);
            self.last_pi_resumed_session_id = Some(resumed_sid.clone());
            let _ = self.db.append_journal_event(
                Some(local_tid),
                "pi.session.resumed",
                &serde_json::json!({
                    "native_session_id": resumed_sid,
                    "resume_latency_ms": latency_ms,
                    "empty_config_restored": empty_config_restored,
                })
                .to_string(),
                now,
            );
            let msg = if empty_config_restored {
                format!("已冷续 Pi 空会话并还原配置（耗时 {latency_ms} ms）")
            } else {
                format!("已恢复 Pi 原会话（冷续耗时 {latency_ms} ms）")
            };
            self.emit_pi_reclaim_report(Some(local_tid), ReclaimPhase::Idle, Vec::new(), msg, false);
        } else {
            self.emit_pi_reclaim_report(
                Some(local_tid),
                ReclaimPhase::Idle,
                Vec::new(),
                "Pi 会话进程已启动（空闲达阈值将按门禁自动回收）".to_string(),
                false,
            );
        }

        Ok(PiEnsureOutcome {
            cold_resumed: is_cold_resume,
            resumed_session_id: if is_cold_resume { native_sid } else { None },
            resume_latency_ms,
            empty_config_restored,
        })
    }

    pub(super) fn handle_prepare_pi_session(&mut self, thread_id: String, now: i64) {
        let Some(thread) = self
            .db
            .get_thread_metadata(&thread_id, now)
            .ok()
            .flatten()
        else {
            self.emit(CoreEvent::Error {
                operation: "PreparePiSession".into(),
                message: format!("thread '{thread_id}' not found"),
            });
            return;
        };
        if thread.harness != HarnessKind::Pi || self.pi_factory.is_none() {
            return;
        }
        let started_at = Instant::now();
        match self.ensure_pi_client_for_thread(
            &thread.id,
            &thread.workspace_id,
            now,
            Some(started_at),
        ) {
            Ok(outcome) => {
                // On initial creation of an empty Pi session (not a cold resume), persist any
                // thread-level model & thinking overrides into the native JSONL v3 file right away.
                if !outcome.cold_resumed
                    && let Some(client) = self.pi_clients.get(&thread.id)
                {
                    let mut config_err: Option<HarnessError> = None;
                    if let Some(ref model_ref) = thread.model_id {
                        match split_pi_model_ref(model_ref, &self.pi_catalog) {
                            Some((provider, id)) => {
                                if let Err(err) = client.set_model(&provider, &id) {
                                    config_err = Some(err);
                                }
                            }
                            None => {
                                config_err = Some(HarnessError::new(format!(
                                    "Pi 模型 '{}' 不在当前可用模型目录中",
                                    model_ref.trim()
                                )));
                            }
                        }
                    }
                    if config_err.is_none()
                        && let Some(level) = thread.thinking_level
                    {
                        match validate_pi_thinking_level(
                            &self.pi_catalog,
                            &self.pi_thinking_levels,
                            thread.model_id.as_deref(),
                            level,
                        ) {
                            Ok(wire_level) => {
                                if let Err(err) = client.set_thinking_level(wire_level) {
                                    config_err = Some(err);
                                }
                            }
                            Err(err) => {
                                config_err = Some(err);
                            }
                        }
                    }
                    if let Some(err) = config_err {
                        self.emit(CoreEvent::Error {
                            operation: "PreparePiSession".into(),
                            message: err.message,
                        });
                    } else {
                        self.touch_pi_activity(&thread.id);
                    }
                }
            }
            Err(err) => {
                self.persist_and_emit_notice(
                    &thread.id,
                    "pi-prepare-err",
                    format!("Pi 会话冷续/准备失败：{}", err.message),
                    now,
                );
                self.emit(CoreEvent::Error {
                    operation: "PreparePiSession".into(),
                    message: err.message,
                });
            }
        }
    }

    // Pi may defer creating the JSONL until the first turn ends. Both delegation
    // acceptance and watch delivery require a complete native binding.
    pub(super) fn pi_acceptance_evidence(
        &self,
        thread_id: &str,
        now: i64,
    ) -> Option<NativeAcceptanceEvidence> {
        let session_id = self
            .db
            .get_thread_metadata(thread_id, now)
            .ok()??
            .native_session_id
            .filter(|s| !s.trim().is_empty())?;
        let session_file = self.db.get_thread_native_session_file(thread_id).ok()??;
        Some(NativeAcceptanceEvidence::Pi {
            session_id,
            session_file,
            rpc_command_id: None,
        })
    }

    pub(super) fn dispatch_pi_prompt(
        &mut self,
        thread: &ThreadSummary,
        content: &str,
        images: Vec<ImageAttachment>,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        submitted_at: Instant,
    ) {
        if self.pi_factory.is_none() {
            return;
        }
        let now = unix_epoch_ms();
        if content.trim().is_empty() && images.is_empty() {
            self.emit(CoreEvent::Error {
                operation: "PiSubmitPrompt".into(),
                message: "Pi prompt 不能为空（既无正文也无图片附件）".to_string(),
            });
            return;
        }

        let effective_content =
            self.apply_worktree_forbid_prompt_prefix(&thread.id, &thread.workspace_id, content);

        // If Pi already has an active turn on this thread, inject via `steer`.
        if self.active_pi_turns.contains_key(&thread.id)
            && let Some(client) = self.pi_clients.get(&thread.id)
        {
            let pi_images_res: Result<Vec<PiImageContent>, HarnessError> = if images.is_empty() {
                Ok(Vec::new())
            } else {
                let effective_model = model_id
                    .clone()
                    .or_else(|| thread.model_id.clone());
                validate_pi_model_supports_images(&self.pi_catalog, effective_model.as_deref())
                    .and_then(|()| {
                        encode_validated_images_base64(self.db.attachments_dir(), &images)
                    })
                    .map(|pairs| {
                        pairs
                            .into_iter()
                            .map(|(mime_type, data_base64)| PiImageContent {
                                mime_type,
                                data_base64,
                            })
                            .collect()
                    })
            };
            let pi_images = match pi_images_res {
                Ok(imgs) => imgs,
                Err(err) => {
                    self.persist_and_emit_notice(
                        &thread.id,
                        "pi-err",
                        format!("Pi 图像引导被拒绝：{}", err.message),
                        now,
                    );
                    self.emit(CoreEvent::Error {
                        operation: "PiSteer".into(),
                        message: err.message,
                    });
                    return;
                }
            };
            match client.steer_with_images(&effective_content, &pi_images) {
                Ok(res) => {
                    self.touch_pi_activity(&thread.id);
                    self.record_child_turn_activity(&thread.id);
                    let _ = self.db.append_journal_event(
                        Some(&thread.id),
                        "pi.turn.steered",
                        &serde_json::json!({ "disposition": res.disposition }).to_string(),
                        now,
                    );
                    self.update_pi_running_action_summary(
                        &thread.id,
                        "已向 Pi 运行中回合注入引导消息…".to_string(),
                        now,
                    );
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: "PiSteer".into(),
                        message: err.message,
                    });
                }
            }
            return;
        }

        let explicit_model = model_id.clone();
        let explicit_thinking = thinking_level;

        let setup_res: Result<(), (HarnessError, bool)> = (|| {
            let ensured = self
                .ensure_pi_client_for_thread(&thread.id, &thread.workspace_id, now, Some(submitted_at))
                .map_err(|err| (err, false))?;
            let refreshed_meta = self
                .db
                .get_thread_metadata(&thread.id, now)
                .ok()
                .flatten();
            let effective_model = explicit_model
                .clone()
                .or_else(|| refreshed_meta.as_ref().and_then(|m| m.model_id.clone()))
                .or_else(|| thread.model_id.clone());
            let effective_thinking = explicit_thinking
                .or_else(|| refreshed_meta.as_ref().and_then(|m| m.thinking_level))
                .or(thread.thinking_level);

            if !images.is_empty() {
                validate_pi_model_supports_images(&self.pi_catalog, effective_model.as_deref())
                    .map_err(|err| (err, false))?;
            }
            let pi_images: Vec<PiImageContent> = if images.is_empty() {
                Vec::new()
            } else {
                encode_validated_images_base64(self.db.attachments_dir(), &images)
                    .map_err(|err| (err, false))?
                    .into_iter()
                    .map(|(mime_type, data_base64)| PiImageContent {
                        mime_type,
                        data_base64,
                    })
                    .collect()
            };

            let client = self
                .pi_clients
                .get(&thread.id)
                .ok_or_else(|| (HarnessError::new("Pi 会话进程未就绪"), false))?;
            // Skip redundant `set_model`/`set_thinking_level` when empty-session cold resume just
            // restored the exact saved config and the caller did not supply an explicit override.
            let should_apply_model = !ensured.empty_config_restored || explicit_model.is_some();
            let should_apply_thinking =
                !ensured.empty_config_restored || explicit_thinking.is_some();

            if should_apply_model && let Some(ref model_ref) = effective_model {
                let Some((provider, id)) = split_pi_model_ref(model_ref, &self.pi_catalog) else {
                    let available: Vec<String> =
                        self.pi_catalog.iter().map(PiNativeModel::model_ref).collect();
                    return Err((
                        HarnessError::new(format!(
                            "Pi 模型 '{}' 不在当前可用模型目录中（可用列表：[{}]）",
                            model_ref.trim(),
                            available.join(", ")
                        )),
                        false,
                    ));
                };
                let _ = client.set_model(&provider, &id).map_err(|err| (err, false))?;
            }
            if should_apply_thinking && let Some(level) = effective_thinking {
                let wire_level = validate_pi_thinking_level(
                    &self.pi_catalog,
                    &self.pi_thinking_levels,
                    effective_model.as_deref(),
                    level,
                )
                .map_err(|err| (err, false))?;
                client
                    .set_thinking_level(wire_level)
                    .map_err(|err| (err, false))?;
            }
            let _ = (ensured.resumed_session_id, ensured.resume_latency_ms);
            if let Some(wake) = self.in_flight_watch_wakes.get_mut(&thread.id) {
                wake.dispatch_attempted = true;
            }
            client
                .prompt_with_images(&effective_content, &pi_images)
                .map_err(|err| (err, true))?;
            Ok(())
        })();

        match setup_res {
            Ok(()) => {
                self.touch_pi_activity(&thread.id);
                self.record_child_turn_activity(&thread.id);
                let turn_token = self.next_pi_turn_token();
                let metrics = TurnMetrics {
                    elapsed_secs: Some(0),
                    context_used_tokens: thread.turn_metrics.context_used_tokens,
                    context_window_tokens: thread.turn_metrics.context_window_tokens,
                };
                let initial_summary = "Pi 正在思考与执行…".to_string();
                self.active_pi_turns.insert(
                    thread.id.clone(),
                    ActivePiTurn {
                        turn_token,
                        agent_started: false,
                        started_at: Instant::now(),
                        first_output_at: None,
                        last_elapsed_secs: 0,
                        last_action_summary: initial_summary.clone(),
                        turn_metrics: metrics.clone(),
                        active_message_id: None,
                        in_flight_text: HashMap::new(),
                        in_flight_thinking: HashMap::new(),
                        in_flight_tools: HashMap::new(),
                        confirmed_file_changes: Vec::new(),
                        had_error: false,
                    },
                );
                let running = ThreadRunState::Running {
                    action_summary: initial_summary,
                };
                let _ = self
                    .db
                    .update_thread_state_and_metrics(&thread.id, &running, &metrics, now);
                if let Some(acceptance) = self.pi_acceptance_evidence(&thread.id, now) {
                    self.complete_in_flight_watch_wake_delivered(&thread.id, &acceptance, now);
                    self.record_delegation_accepted_for_child(&thread.id, acceptance, now);
                } else if self.in_flight_watch_wakes.contains_key(&thread.id) {
                    self.fail_in_flight_watch_wake_undeliverable(
                        &thread.id,
                        "Pi RPC 已返回成功但缺少完整 session_id/session_file 原生受理证据，已标为 Undeliverable（未自动重发）",
                        now,
                    );
                }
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
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: thread.id.clone(),
                    state: idle,
                    turn_metrics: thread.turn_metrics.clone(),
                });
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
                    self.persist_and_emit_notice(
                        &thread.id,
                        "pi-err",
                        format!("Pi 启动/派发失败：{}", err.message),
                        now,
                    );
                }
                self.emit(CoreEvent::Error {
                    operation: "PiSubmitPrompt".into(),
                    message: err.message,
                });
            }
        }
    }

    pub(super) fn update_pi_running_action_summary(&mut self, local_tid: &str, summary: String, now: i64) {
        let trimmed = summary.trim();
        if trimmed.is_empty() {
            return;
        }
        if self
            .pending_pi_interactions
            .values()
            .any(|p| p.local_thread_id == local_tid)
        {
            return;
        }
        let metrics = if let Some(turn) = self.active_pi_turns.get_mut(local_tid) {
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

    pub(super) fn handle_pi_disconnect(
        &mut self,
        local_tid: String,
        reason: String,
        recent_stderr: Vec<String>,
        now: i64,
    ) {
        self.session_credentials
            .revoke_for_thread(&local_tid, Some(HarnessKind::Pi));
        if let Some(mut client) = self.pi_clients.remove(&local_tid) {
            client.clear_pending_extension_ui();
            let _ = client.shutdown(Duration::from_secs(2));
        }
        if let Some(lifecycle) = self.pi_lifecycles.get_mut(&local_tid) {
            lifecycle.mark_stopped();
        }
        self.on_long_session_compaction_finished(&local_tid, false, now);
        self.pi_last_activity_at.remove(&local_tid);
        self.pi_auto_reclaim_blocked_kinds.remove(&local_tid);
        self.pi_compacting_threads.remove(&local_tid);
        self.pi_aborted_turn_tokens.remove(&local_tid);
        let turn_opt = self.active_pi_turns.remove(&local_tid);
        self.clear_child_turn_activity(&local_tid);
        let had_active_pi_turn = turn_opt.is_some();
        self.handle_in_flight_watch_wake_on_disconnect(&local_tid, "Pi", &reason, now);
        self.pending_pi_interactions
            .retain(|_, p| p.local_thread_id != local_tid);

        let settled_ids =
            self.settle_thread_pending_interactions(&local_tid, "已随 Pi 进程断开结清", now);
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
            "pi.transport.closed",
            &serde_json::json!({
                "reason": reason,
                "settled_interactions": settled_ids.len(),
            })
            .to_string(),
            now,
        );
        self.persist_and_emit_notice(
            &local_tid,
            "pi-disconnected",
            format!("Pi RPC 进程已退出：{reason}{suffix}{settled_note}"),
            now,
        );
        if had_active_pi_turn {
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
        self.emit_pi_reclaim_report(
            Some(&local_tid),
            ReclaimPhase::Idle,
            Vec::new(),
            "Pi 会话进程已退出".to_string(),
            false,
        );
    }

    pub(super) fn handle_pi_event(&mut self, local_tid: String, event: PiEvent) {
        let now = unix_epoch_ms();
        match event {
            PiEvent::AgentStart => {
                self.touch_pi_activity(&local_tid);
                if let Some(client) = self.pi_clients.get(&local_tid) {
                    client.bump_revision();
                }
                if let Some(turn) = self.active_pi_turns.get_mut(&local_tid) {
                    if !turn.agent_started {
                        turn.agent_started = true;
                        // Drop any aborted-before-start tokens that will never emit `AgentEnd`,
                        // while preserving tokens whose `AgentStart` had already fired so their
                        // late `AgentEnd` still gets absorbed cleanly (`R-012`).
                        if let Some(queue) = self.pi_aborted_turn_tokens.get_mut(&local_tid) {
                            queue.retain(|&(_, had_started)| had_started);
                            if queue.is_empty() {
                                self.pi_aborted_turn_tokens.remove(&local_tid);
                            }
                        }
                    }
                } else if self
                    .pi_aborted_turn_tokens
                    .get(&local_tid)
                    .is_some_and(|q| !q.is_empty())
                {
                    // Stale `AgentStart` for a turn that was already stopped before starting;
                    // mark it started so its paired `AgentEnd` will be consumed when it arrives.
                    if let Some(queue) = self.pi_aborted_turn_tokens.get_mut(&local_tid)
                        && let Some((_, had_started)) = queue.iter_mut().find(|(_, s)| !*s)
                    {
                        *had_started = true;
                    }
                    return;
                } else {
                    let turn_token = self.next_pi_turn_token();
                    let metrics = self
                        .db
                        .get_thread_metadata(&local_tid, now)
                        .ok()
                        .flatten()
                        .map(|m| m.turn_metrics)
                        .unwrap_or_else(TurnMetrics::empty);
                    self.active_pi_turns.insert(
                        local_tid.clone(),
                        ActivePiTurn {
                            turn_token,
                            agent_started: true,
                            started_at: Instant::now(),
                            first_output_at: None,
                            last_elapsed_secs: 0,
                            last_action_summary: "Pi 正在执行回合…".to_string(),
                            turn_metrics: TurnMetrics {
                                elapsed_secs: Some(0),
                                ..metrics
                            },
                            active_message_id: None,
                            in_flight_text: HashMap::new(),
                            in_flight_thinking: HashMap::new(),
                            in_flight_tools: HashMap::new(),
                            confirmed_file_changes: Vec::new(),
                            had_error: false,
                        },
                    );
                }
                self.record_child_turn_activity(&local_tid);
                self.update_pi_running_action_summary(
                    &local_tid,
                    "Pi 正在执行回合…".to_string(),
                    now,
                );
            }
            PiEvent::MessageStart { message_id } => {
                if self.is_stale_pi_stream_event(&local_tid) {
                    return;
                }
                if !self.pi_compacting_threads.contains(&local_tid)
                    && let Some(client) = self.pi_clients.get(&local_tid)
                {
                    client.bump_revision();
                }
                self.touch_pi_activity(&local_tid);
                self.record_child_turn_activity(&local_tid);
                if let Some(turn) = self.active_pi_turns.get_mut(&local_tid) {
                    turn.active_message_id = Some(message_id);
                }
            }
            PiEvent::TextDelta { message_id, delta } => {
                if delta.is_empty() || self.is_stale_pi_stream_event(&local_tid) {
                    return;
                }
                if !self.pi_compacting_threads.contains(&local_tid)
                    && let Some(client) = self.pi_clients.get(&local_tid)
                {
                    client.bump_revision();
                }
                self.touch_pi_activity(&local_tid);
                self.record_child_turn_activity(&local_tid);
                if let Some(turn) = self.active_pi_turns.get_mut(&local_tid) {
                    if turn.first_output_at.is_none() && !delta.is_empty() {
                        turn.first_output_at = Some(Instant::now());
                    }
                    turn.active_message_id = Some(message_id.clone());
                    turn.in_flight_text
                        .entry(message_id.clone())
                        .or_default()
                        .push_str(&delta);
                }
                self.emit(CoreEvent::StreamTextDelta {
                    thread_id: local_tid,
                    item_id: message_id,
                    delta,
                });
            }
            PiEvent::TextEnd {
                message_id,
                content,
            } => {
                if self.is_stale_pi_stream_event(&local_tid) {
                    return;
                }
                self.record_child_turn_activity(&local_tid);
                if let Some(text) = content.filter(|s| !s.is_empty())
                    && let Some(turn) = self.active_pi_turns.get_mut(&local_tid)
                {
                    turn.in_flight_text.insert(message_id, text);
                }
            }
            PiEvent::ThinkingDelta { message_id, delta } => {
                if delta.is_empty() || self.is_stale_pi_stream_event(&local_tid) {
                    return;
                }
                self.touch_pi_activity(&local_tid);
                self.record_child_turn_activity(&local_tid);
                let reasoning_id = format!("{message_id}-thinking");
                if let Some(turn) = self.active_pi_turns.get_mut(&local_tid) {
                    if turn.first_output_at.is_none() && !delta.is_empty() {
                        turn.first_output_at = Some(Instant::now());
                    }
                    turn.in_flight_thinking
                        .entry(reasoning_id.clone())
                        .or_default()
                        .push_str(&delta);
                }
                self.emit(CoreEvent::ReasoningDelta {
                    thread_id: local_tid,
                    item_id: reasoning_id,
                    delta,
                    is_summary: false,
                });
            }
            PiEvent::ThinkingEnd {
                message_id,
                content,
            } => {
                if self.is_stale_pi_stream_event(&local_tid) {
                    return;
                }
                self.record_child_turn_activity(&local_tid);
                let reasoning_id = format!("{message_id}-thinking");
                let text = content
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        self.active_pi_turns
                            .get_mut(&local_tid)
                            .and_then(|t| t.in_flight_thinking.remove(&reasoning_id))
                    })
                    .unwrap_or_default();
                if !text.trim().is_empty() {
                    let rec = ToolCallRecord {
                        id: reasoning_id,
                        category: ToolCategory::Agent,
                        tool_name: "reasoning".to_string(),
                        summary: "Pi 思考过程".to_string(),
                        status: ToolStatus::Succeeded,
                        line_count: Some(text.lines().count()),
                        duration_ms: None,
                        payload: ToolPayload::Text { detail: text },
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
                            thread_id: local_tid,
                            item: seq_item,
                        });
                    }
                }
            }
            PiEvent::MessageEnd {
                message_id,
                stop_reason,
                error_message,
                text,
                thinking,
            } => {
                if self.is_stale_pi_stream_event(&local_tid) {
                    return;
                }
                self.touch_pi_activity(&local_tid);
                self.record_child_turn_activity(&local_tid);
                let reasoning_id = format!("{message_id}-thinking");
                let final_thinking = thinking
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        self.active_pi_turns
                            .get_mut(&local_tid)
                            .and_then(|t| t.in_flight_thinking.remove(&reasoning_id))
                    });
                if let Some(think_text) = final_thinking {
                    let rec = ToolCallRecord {
                        id: reasoning_id,
                        category: ToolCategory::Agent,
                        tool_name: "reasoning".to_string(),
                        summary: "Pi 思考过程".to_string(),
                        status: ToolStatus::Succeeded,
                        line_count: Some(think_text.lines().count()),
                        duration_ms: None,
                        payload: ToolPayload::Text { detail: think_text },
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

                let streamed = self
                    .active_pi_turns
                    .get_mut(&local_tid)
                    .and_then(|t| t.in_flight_text.remove(&message_id));
                let final_text = text
                    .filter(|s| !s.is_empty())
                    .or(streamed)
                    .unwrap_or_default();
                if !final_text.is_empty() {
                    let ts = crate::store::format_transcript_timestamp_label(now, now);
                    let item = TranscriptItem::assistant(message_id, final_text, ts, false);
                    if let Ok((seq_item, _)) =
                        self.db.upsert_transcript_item(&local_tid, &item, now)
                    {
                        self.emit(CoreEvent::TranscriptItemUpserted {
                            thread_id: local_tid.clone(),
                            item: seq_item,
                        });
                    }
                }

                if stop_reason.as_deref() == Some("error") || error_message.is_some() {
                    if let Some(turn) = self.active_pi_turns.get_mut(&local_tid) {
                        turn.had_error = true;
                    }
                    let msg = error_message.unwrap_or_else(|| "Pi 消息以错误终止".to_string());
                    self.persist_and_emit_notice(
                        &local_tid,
                        "pi-msg-err",
                        format!("Pi 执行异常：{msg}"),
                        now,
                    );
                }
            }
            PiEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
            } => {
                if !self.pi_compacting_threads.contains(&local_tid)
                    && let Some(client) = self.pi_clients.get(&local_tid)
                {
                    client.bump_revision();
                }
                self.touch_pi_activity(&local_tid);
                self.record_child_turn_activity(&local_tid);
                if let Some(turn) = self.active_pi_turns.get_mut(&local_tid) {
                    turn.in_flight_tools.insert(
                        tool_call_id.clone(),
                        ActivePiToolState {
                            tool_name: tool_name.clone(),
                            args: args.clone(),
                            output: String::new(),
                            started_at: Instant::now(),
                        },
                    );
                }
                let rec = build_pi_tool_call_record(
                    &tool_call_id,
                    &tool_name,
                    &args,
                    ToolStatus::Running,
                    "",
                    Vec::new(),
                    None,
                );
                let action_summary = format!("Pi 执行工具：{}", rec.summary);
                let item = TranscriptItem::tool_call(rec);
                if let Ok((seq_item, _)) = self.db.upsert_transcript_item(&local_tid, &item, now) {
                    self.emit(CoreEvent::TranscriptItemUpserted {
                        thread_id: local_tid.clone(),
                        item: seq_item,
                    });
                }
                self.update_pi_running_action_summary(&local_tid, action_summary, now);
            }
            PiEvent::ToolExecutionUpdate {
                tool_call_id,
                output,
                ..
            } => {
                if output.is_empty() {
                    return;
                }
                self.touch_pi_activity(&local_tid);
                self.record_child_turn_activity(&local_tid);
                let delta = if let Some(turn) = self.active_pi_turns.get_mut(&local_tid)
                    && let Some(tool) = turn.in_flight_tools.get_mut(&tool_call_id)
                {
                    if output.starts_with(&tool.output) {
                        let d = output[tool.output.len()..].to_string();
                        tool.output = output;
                        d
                    } else {
                        tool.output.push_str(&output);
                        output
                    }
                } else {
                    output
                };
                if !delta.is_empty() {
                    self.emit(CoreEvent::ToolOutputDelta {
                        thread_id: local_tid,
                        item_id: tool_call_id,
                        delta,
                    });
                }
            }
            PiEvent::ToolExecutionEnd {
                tool_call_id,
                tool_name,
                result_text,
                diff_files,
                is_error,
            } => {
                self.touch_pi_activity(&local_tid);
                self.record_child_turn_activity(&local_tid);
                let prev_state = self
                    .active_pi_turns
                    .get_mut(&local_tid)
                    .and_then(|t| t.in_flight_tools.remove(&tool_call_id));
                let (effective_name, args, fallback_out, duration_ms) = match prev_state {
                    Some(st) => (
                        if tool_name.is_empty() {
                            st.tool_name
                        } else {
                            tool_name
                        },
                        st.args,
                        st.output,
                        Some(st.started_at.elapsed().as_millis() as u64),
                    ),
                    None => (tool_name, serde_json::Value::Null, String::new(), None),
                };
                let final_output = if result_text.is_empty() {
                    fallback_out
                } else {
                    result_text
                };
                let status = if is_error {
                    ToolStatus::Failed
                } else {
                    ToolStatus::Succeeded
                };
                let confirmed_diffs: Vec<UnifiedDiffFile> = if !is_error {
                    diff_files
                        .iter()
                        .filter(|f| f.confirmed && !f.path.trim().is_empty())
                        .cloned()
                        .collect()
                } else {
                    Vec::new()
                };
                let rec = build_pi_tool_call_record(
                    &tool_call_id,
                    &effective_name,
                    &args,
                    status,
                    &final_output,
                    diff_files,
                    duration_ms,
                );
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

                if !confirmed_diffs.is_empty() {
                    let merged = if let Some(turn) = self.active_pi_turns.get_mut(&local_tid) {
                        turn.confirmed_file_changes =
                            merge_confirmed_diff_files(&turn.confirmed_file_changes, &confirmed_diffs);
                        turn.confirmed_file_changes.clone()
                    } else {
                        let existing = self
                            .db
                            .load_thread_turn_changes(&local_tid)
                            .unwrap_or_default();
                        merge_confirmed_diff_files(&existing, &confirmed_diffs)
                    };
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
            PiEvent::CompactionStarted { reason } => {
                self.pi_compacting_threads.insert(local_tid.clone());
                if let Some(client) = self.pi_clients.get(&local_tid) {
                    client.set_compacted_tokens_after(None);
                    let _ = client.bump_revision_keeping_settling(true);
                }
                self.touch_pi_activity(&local_tid);
                if self.active_pi_turns.contains_key(&local_tid) {
                    self.record_child_turn_activity(&local_tid);
                }
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "pi.compaction.started",
                    &serde_json::json!({ "reason": reason }).to_string(),
                    now,
                );
                self.update_pi_running_action_summary(
                    &local_tid,
                    "Pi 正在压缩上下文…".to_string(),
                    now,
                );
            }
            PiEvent::CompactionCompleted {
                outcome,
                summary,
                error_message,
                tokens_before,
                estimated_tokens_after,
            } => {
                self.pi_compacting_threads.remove(&local_tid);
                self.touch_pi_activity(&local_tid);
                if self.active_pi_turns.contains_key(&local_tid) {
                    self.record_child_turn_activity(&local_tid);
                }
                let text = match outcome {
                    PiCompactionOutcome::Completed => summary
                        .filter(|s| !s.trim().is_empty())
                        .map(|s| format!("Pi 上下文压缩完成：{s}"))
                        .unwrap_or_else(|| "Pi 上下文压缩已完成。".to_string()),
                    PiCompactionOutcome::Aborted => "Pi 上下文压缩已中止。".to_string(),
                    PiCompactionOutcome::Failed => {
                        let err = error_message.unwrap_or_else(|| "未知错误".to_string());
                        format!("Pi 上下文压缩失败：{err}")
                    }
                };
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "pi.compaction.completed",
                    &serde_json::json!({
                        "text": text,
                        "tokens_before": tokens_before,
                        "estimated_tokens_after": estimated_tokens_after,
                    })
                    .to_string(),
                    now,
                );
                self.persist_and_emit_notice(&local_tid, "pi-compaction", text, now);

                if outcome == PiCompactionOutcome::Completed
                    && let Some(client) = self.pi_clients.get(&local_tid)
                {
                    client.set_compacted_tokens_after(estimated_tokens_after.filter(|&v| v > 0));
                }

                // P-02: if `AgentEnd` arrived while compaction was active, re-schedule `get_state`
                // idle verification now that compaction has completed.
                if let Some(client) = self.pi_clients.get(&local_tid)
                    && let Some(new_rev) = client.bump_revision_keeping_settling(false)
                {
                    client.schedule_idle_check(
                        new_rev,
                        PI_IDLE_CHECK_MAX_RETRIES,
                        PI_IDLE_CHECK_RETRY_DELAY,
                    );
                }

                if outcome == PiCompactionOutcome::Completed {
                    let _ =
                        self.refresh_pi_usage_from_stats(&local_tid, None, None, None, true, now);
                }
                self.on_long_session_compaction_finished(
                    &local_tid,
                    outcome == PiCompactionOutcome::Completed,
                    now,
                );
            }
            PiEvent::TurnEnd { usage_tokens } => {
                if self.is_stale_pi_stream_event(&local_tid) {
                    return;
                }
                self.touch_pi_activity(&local_tid);
                if usage_tokens.is_some_and(|t| t > 0)
                    && let Some(client) = self.pi_clients.get(&local_tid)
                {
                    client.set_compacted_tokens_after(None);
                }
                let _ = self.refresh_pi_usage_from_stats(
                    &local_tid,
                    None,
                    None,
                    usage_tokens,
                    true,
                    now,
                );
            }
            PiEvent::ModelChanged {
                provider,
                model_id,
                model,
            } => {
                self.touch_pi_activity(&local_tid);
                let model_window = model
                    .as_ref()
                    .and_then(|m| m.context_window.filter(|&w| w > 0))
                    .or_else(|| {
                        let (p, mid) = model
                            .as_ref()
                            .map(|m| (m.provider.as_str(), m.id.as_str()))
                            .unwrap_or((provider.as_str(), model_id.as_str()));
                        self.pi_catalog
                            .iter()
                            .find(|c| {
                                c.provider.eq_ignore_ascii_case(p)
                                    && c.id.eq_ignore_ascii_case(mid)
                            })
                            .and_then(|c| c.context_window.filter(|&w| w > 0))
                    });
                let _ = self.refresh_pi_usage_from_stats(
                    &local_tid,
                    model_window,
                    None,
                    None,
                    true,
                    now,
                );
            }
            PiEvent::OversizedFrameSkipped {
                frame_type,
                total_bytes,
                content_lost,
            } => {
                self.touch_pi_activity(&local_tid);
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "pi.frame.oversized",
                    &serde_json::json!({
                        "frame_type": frame_type,
                        "total_bytes": total_bytes,
                        "content_lost": content_lost,
                    })
                    .to_string(),
                    now,
                );
                if content_lost {
                    let kind_label = frame_type.as_deref().unwrap_or("unknown");
                    let size_kib = total_bytes.div_ceil(1024);
                    self.persist_and_emit_notice(
                        &local_tid,
                        "pi-oversized-frame",
                        format!(
                            "Pi 单帧输出内容过大（约 {size_kib} KiB，事件类型：{kind_label}），已截断跳过原始内容并保留生命周期状态。"
                        ),
                        now,
                    );
                }
            }
            PiEvent::ExtensionUiLimitExceeded { dialog_id, reason } => {
                self.touch_pi_activity(&local_tid);
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "pi.dialog.limit_exceeded",
                    &serde_json::json!({
                        "dialog_id": dialog_id,
                        "reason": reason,
                    })
                    .to_string(),
                    now,
                );
                self.persist_and_emit_notice(
                    &local_tid,
                    "pi-dialog-limit",
                    format!("Pi 扩展对话框超出配额上限：{reason}"),
                    now,
                );
            }
            PiEvent::ExtensionUiRequest(req) => {
                self.touch_pi_activity(&local_tid);
                if self.active_pi_turns.contains_key(&local_tid) {
                    self.record_child_turn_activity(&local_tid);
                }
                let interaction_id = self.next_notice_id("pi-ui");
                let (card, pending_ref) =
                    req.to_interaction_card_with_id(interaction_id.clone());
                let item = TranscriptItem::interaction(format!("int-{interaction_id}"), card);
                match self
                    .db
                    .record_pending_interaction(&local_tid, &item, pending_ref, now)
                {
                    Ok(Some((updated_thread, seq_item))) => {
                        self.pending_pi_interactions.insert(
                            interaction_id,
                            PendingPiInteraction {
                                local_thread_id: local_tid,
                                request: req,
                            },
                        );
                        self.emit(CoreEvent::InteractionRequested {
                            updated_thread,
                            item: seq_item,
                        });
                    }
                    Ok(None) => {
                        if let Some(client) = self.pi_clients.get(&local_tid) {
                            let _ = client.respond_extension_ui(req.build_cancel_response());
                        }
                    }
                    Err(err) => {
                        if let Some(client) = self.pi_clients.get(&local_tid) {
                            let _ = client.respond_extension_ui(req.build_cancel_response());
                        }
                        self.emit(CoreEvent::Error {
                            operation: "PiExtensionUiRequest".into(),
                            message: err.to_string(),
                        });
                    }
                }
            }
            PiEvent::ExtensionUiNotify { message, .. } => {
                self.persist_and_emit_notice(&local_tid, "pi-notify", message, now);
            }
            PiEvent::Error { message } => {
                if let Some(turn) = self.active_pi_turns.get_mut(&local_tid) {
                    turn.had_error = true;
                }
                self.persist_and_emit_notice(
                    &local_tid,
                    "pi-runtime-err",
                    format!("Pi 错误：{message}"),
                    now,
                );
                self.emit(CoreEvent::Error {
                    operation: "PiRuntime".into(),
                    message,
                });
            }
            PiEvent::AgentEnd {
                stop_reason,
                error_message,
                authoritative_text,
                authoritative_thinking,
            } => {
                // R-012: ignore stale `AgentEnd` belonging to a previously stopped turn so it
                // never deletes or clobbers a newly started `ActivePiTurn`.
                if self.consume_stale_pi_agent_end(&local_tid) {
                    self.touch_pi_activity(&local_tid);
                    return;
                }
                self.touch_pi_activity(&local_tid);
                let turn_token = self.active_pi_turns.get(&local_tid).map(|t| t.turn_token);
                let waiting_compaction = self.pi_compacting_threads.contains(&local_tid);
                let settling = PiSettlingTurn {
                    revision: 0,
                    turn_token,
                    stop_reason,
                    error_message,
                    authoritative_text,
                    authoritative_thinking,
                    waiting_compaction,
                };
                if let Some(client) = self.pi_clients.get(&local_tid) {
                    let rev = client.begin_settling(settling);
                    if waiting_compaction {
                        self.update_pi_running_action_summary(
                            &local_tid,
                            "Pi 正在压缩上下文，完成后结束回合…".to_string(),
                            now,
                        );
                    } else {
                        client.schedule_idle_check(
                            rev,
                            PI_IDLE_CHECK_MAX_RETRIES,
                            PI_IDLE_CHECK_RETRY_DELAY,
                        );
                    }
                } else {
                    self.finalize_pi_turn(&local_tid, settling, None, now);
                }
            }
            PiEvent::IdleCheckResolved { revision, outcome } => {
                let Some(settling) = self.pi_clients.get(&local_tid).and_then(|client| {
                    if client.current_revision() == revision {
                        client
                            .settling_state()
                            .filter(|s| s.revision == revision && !s.waiting_compaction)
                    } else {
                        None
                    }
                }) else {
                    return;
                };
                let current_turn_token = self.active_pi_turns.get(&local_tid).map(|t| t.turn_token);
                if settling.turn_token.is_some() && current_turn_token != settling.turn_token {
                    if let Some(client) = self.pi_clients.get(&local_tid) {
                        let _ = client.take_settling_if_revision(revision);
                    }
                    return;
                }

                match outcome {
                    PiIdleCheckOutcome::Idle(state) => {
                        if let Some(taken) = self
                            .pi_clients
                            .get(&local_tid)
                            .and_then(|c| c.take_settling_if_revision(revision))
                        {
                            self.finalize_pi_turn(&local_tid, taken, Some(state), now);
                        }
                    }
                    PiIdleCheckOutcome::Compacting(_state) => {
                        self.pi_compacting_threads.insert(local_tid.clone());
                        if let Some(client) = self.pi_clients.get(&local_tid) {
                            client.mark_settling_waiting_compaction(revision);
                        }
                        self.touch_pi_activity(&local_tid);
                        self.update_pi_running_action_summary(
                            &local_tid,
                            "Pi 正在压缩上下文，完成后结束回合…".to_string(),
                            now,
                        );
                    }
                    PiIdleCheckOutcome::StillBusy(state) => {
                        if let Some(client) = self.pi_clients.get(&local_tid) {
                            let _ = client.take_settling_if_revision(revision);
                        }
                        self.touch_pi_activity(&local_tid);
                        if state.pending_message_count > 0 {
                            self.update_pi_running_action_summary(
                                &local_tid,
                                format!(
                                    "Pi 尚有 {} 条待处理消息，等待空闲…",
                                    state.pending_message_count
                                ),
                                now,
                            );
                        }
                    }
                    PiIdleCheckOutcome::Failed(_err) => {
                        if let Some(taken) = self
                            .pi_clients
                            .get(&local_tid)
                            .and_then(|c| c.take_settling_if_revision(revision))
                        {
                            self.finalize_pi_turn(&local_tid, taken, None, now);
                        }
                    }
                }
            }
            PiEvent::SessionStatsResolved {
                revision,
                stats,
                fallback_usage_tokens,
                fallback_window_tokens,
                fallback_context_usage,
            } => {
                let Some((is_current, compacted_after)) =
                    self.pi_clients.get(&local_tid).map(|client| {
                        (
                            client.current_revision() == revision,
                            client.compacted_tokens_after(),
                        )
                    })
                else {
                    return;
                };
                if !is_current {
                    return;
                }

                let stats_usage = stats.and_then(|s| s.context_usage);
                let stats_valid = stats_usage
                    .as_ref()
                    .filter(|u| !u.is_all_zero_measurement());
                let state_valid = fallback_context_usage
                    .as_ref()
                    .filter(|u| !u.is_all_zero_measurement());

                let measured_tokens = stats_valid
                    .and_then(PiContextUsage::measured_tokens)
                    .or_else(|| state_valid.and_then(PiContextUsage::measured_tokens));

                if measured_tokens.is_some()
                    && let Some(client) = self.pi_clients.get(&local_tid)
                {
                    let _ = client.take_compacted_tokens_after();
                }

                let resolved_used = measured_tokens
                    .or_else(|| compacted_after.filter(|&v| v > 0))
                    .or_else(|| fallback_usage_tokens.filter(|&v| v > 0));

                let resolved_window = stats_valid
                    .and_then(PiContextUsage::measured_window)
                    .or_else(|| state_valid.and_then(PiContextUsage::measured_window))
                    .or_else(|| fallback_window_tokens.filter(|&w| w > 0));

                if resolved_used.is_some() || resolved_window.is_some() {
                    let metrics = if let Some(turn) = self.active_pi_turns.get_mut(&local_tid) {
                        if let Some(used) = resolved_used {
                            turn.turn_metrics.context_used_tokens = Some(used);
                        }
                        if let Some(win) = resolved_window {
                            turn.turn_metrics.context_window_tokens = Some(win);
                        }
                        turn.turn_metrics.clone()
                    } else {
                        let mut existing = self
                            .db
                            .get_thread_metadata(&local_tid, now)
                            .ok()
                            .flatten()
                            .map(|m| m.turn_metrics)
                            .unwrap_or_else(TurnMetrics::empty);
                        if let Some(used) = resolved_used {
                            existing.context_used_tokens = Some(used);
                        }
                        if let Some(win) = resolved_window {
                            existing.context_window_tokens = Some(win);
                        }
                        existing
                    };
                    let _ = self.db.update_thread_turn_metrics(&local_tid, &metrics, now);
                    self.emit(CoreEvent::TurnMetricsUpdated {
                        thread_id: local_tid.clone(),
                        turn_metrics: metrics,
                    });

                    let mut snap = self
                        .db
                        .load_thread_usage_metrics(&local_tid)
                        .ok()
                        .flatten()
                        .unwrap_or_default();
                    if let Some(used) = resolved_used {
                        snap.context_used_tokens = Some(used);
                    }
                    if let Some(win) = resolved_window {
                        snap.context_window_tokens = Some(win);
                    }
                    snap.recompute_context_permille();
                    snap.data_source = Some("Pi get_session_stats".to_string());
                    let usage_permille = snap.context_usage_permille;
                    let _ = self.db.update_thread_usage_metrics(&local_tid, &snap);
                    self.emit(CoreEvent::ThreadUsageUpdated {
                        thread_id: local_tid.clone(),
                        usage: snap,
                    });
                    self.on_long_session_usage_updated(&local_tid, usage_permille, now);
                }
            }
            PiEvent::TransportClosed {
                reason,
                recent_stderr,
            } => {
                self.handle_pi_disconnect(local_tid, reason, recent_stderr, now);
            }
        }
    }

    /// Schedules a non-blocking `get_session_stats` refresh on the live Pi client (`WO-093`, `B7`)
    /// so slow or unresponsive Pi runtimes never stall the `CoreWorker` main loop.
    ///
    /// Returns immediate non-blocking fallback measurements (`fallback_state_usage`, post-compaction
    /// `estimated_tokens_after`, `fallback_usage_tokens`, `fallback_window_tokens`) while the
    /// authoritative `get_session_stats` response resolves asynchronously via
    /// [`PiEvent::SessionStatsResolved`].
    pub(super) fn refresh_pi_usage_from_stats(
        &mut self,
        local_tid: &str,
        fallback_window_tokens: Option<u64>,
        fallback_state_usage: Option<&PiContextUsage>,
        fallback_usage_tokens: Option<u64>,
        _emit_events: bool,
        _now: i64,
    ) -> (Option<u64>, Option<u64>) {
        let compacted_after = if let Some(client) = self.pi_clients.get(local_tid) {
            let revision = client.current_revision();
            client.schedule_session_stats_refresh(
                revision,
                fallback_usage_tokens,
                fallback_window_tokens,
                fallback_state_usage.cloned(),
            );
            client.compacted_tokens_after()
        } else {
            None
        };

        let state_valid = fallback_state_usage.filter(|u| !u.is_all_zero_measurement());
        let resolved_used = state_valid
            .and_then(PiContextUsage::measured_tokens)
            .or_else(|| compacted_after.filter(|&v| v > 0))
            .or_else(|| fallback_usage_tokens.filter(|&v| v > 0));
        let resolved_window = state_valid
            .and_then(PiContextUsage::measured_window)
            .or_else(|| fallback_window_tokens.filter(|&w| w > 0));

        (resolved_used, resolved_window)
    }

    /// Completes a settled Pi turn after `get_state` confirmed idle (or fallback teardown):
    /// cancels residual pending dialogs (`P-01`), flushes in-flight streams, refreshes session
    /// stats (`P-03`), persists terminal state, and signals delegation/watch observers.
    pub(super) fn finalize_pi_turn(
        &mut self,
        local_tid: &str,
        settling: PiSettlingTurn,
        idle_state: Option<PiSessionState>,
        now: i64,
    ) {
        self.pi_compacting_threads.remove(local_tid);
        self.touch_pi_activity(local_tid);

        // P-01: cancel any residual pending extension dialogs at turn end and reply `cancelled: true`.
        let cancelled_wire_ids = self
            .pi_clients
            .get(local_tid)
            .map(PiClient::cancel_all_pending_extension_ui)
            .unwrap_or_default();
        let stale_interaction_ids: Vec<String> = self
            .pending_pi_interactions
            .iter()
            .filter(|(_, p)| p.local_thread_id == local_tid)
            .map(|(iid, _)| iid.clone())
            .collect();
        for iid in &stale_interaction_ids {
            self.pending_pi_interactions.remove(iid);
        }
        if !cancelled_wire_ids.is_empty() || !stale_interaction_ids.is_empty() {
            let _ = self.settle_thread_pending_interactions(
                local_tid,
                "已随 Pi 回合结束自动取消",
                now,
            );
        }

        let turn_opt = self.active_pi_turns.remove(local_tid);
        self.clear_child_turn_activity(local_tid);
        let mut had_error = false;
        let mut turn_duration_ms: Option<u64> = None;
        let mut turn_ttft_ms: Option<u64> = None;
        let mut metrics = self
            .db
            .get_thread_metadata(local_tid, now)
            .ok()
            .flatten()
            .map(|m| m.turn_metrics)
            .unwrap_or_else(TurnMetrics::empty);

        if let Some(turn) = turn_opt {
            had_error = turn.had_error;
            metrics = turn.turn_metrics;
            turn_duration_ms = Some(turn.started_at.elapsed().as_millis() as u64);
            turn_ttft_ms = turn
                .first_output_at
                .map(|t| t.saturating_duration_since(turn.started_at).as_millis() as u64);
            metrics.elapsed_secs = Some(turn.started_at.elapsed().as_secs());

            for (think_id, think_text) in turn.in_flight_thinking {
                if !think_text.trim().is_empty() {
                    let rec = ToolCallRecord {
                        id: think_id,
                        category: ToolCategory::Agent,
                        tool_name: "reasoning".to_string(),
                        summary: "Pi 思考过程".to_string(),
                        status: ToolStatus::Succeeded,
                        line_count: Some(think_text.lines().count()),
                        duration_ms: None,
                        payload: ToolPayload::Text { detail: think_text },
                        expanded: false,
                    };
                    let item = TranscriptItem::tool_call(rec);
                    if let Ok((seq_item, _)) = self.db.upsert_transcript_item(local_tid, &item, now)
                    {
                        self.emit(CoreEvent::TranscriptItemUpserted {
                            thread_id: local_tid.to_string(),
                            item: seq_item,
                        });
                    }
                }
            }

            let mut flushed_any_text = false;
            for (msg_id, text) in turn.in_flight_text {
                if !text.is_empty() {
                    flushed_any_text = true;
                    let ts = crate::store::format_transcript_timestamp_label(now, now);
                    let item = TranscriptItem::assistant(msg_id, text, ts, false);
                    if let Ok((seq_item, _)) = self.db.upsert_transcript_item(local_tid, &item, now)
                    {
                        self.emit(CoreEvent::TranscriptItemUpserted {
                            thread_id: local_tid.to_string(),
                            item: seq_item,
                        });
                    }
                }
            }
            if !flushed_any_text
                && let Some(auth_text) = settling.authoritative_text.filter(|s| !s.is_empty())
                && let Some(msg_id) = turn.active_message_id
            {
                let ts = crate::store::format_transcript_timestamp_label(now, now);
                let item = TranscriptItem::assistant(msg_id, auth_text, ts, false);
                if let Ok((seq_item, _)) = self.db.upsert_transcript_item(local_tid, &item, now) {
                    self.emit(CoreEvent::TranscriptItemUpserted {
                        thread_id: local_tid.to_string(),
                        item: seq_item,
                    });
                }
            }
            let _ = settling.authoritative_thinking;
        }

        // P-03: read back `get_session_stats` (falling back to idle_state.context_usage or
        // post-compaction `estimated_tokens_after`; never overwriting prior valid measurements
        // with all-zero usage).
        let state_model_window = idle_state
            .as_ref()
            .and_then(|st| st.model.as_ref())
            .and_then(|m| m.context_window.filter(|&w| w > 0));
        let state_usage_ref = idle_state.as_ref().and_then(|st| st.context_usage.as_ref());
        let (resolved_used, resolved_window) = self.refresh_pi_usage_from_stats(
            local_tid,
            state_model_window,
            state_usage_ref,
            None,
            false,
            now,
        );
        if let Some(used) = resolved_used {
            metrics.context_used_tokens = Some(used);
        }
        if let Some(win) = resolved_window {
            metrics.context_window_tokens = Some(win);
        }

        // Refresh truthful sessionFile binding from the idle `get_state` snapshot.
        if let Some(state) = idle_state
            && let Some(sf) = state
                .session_file
                .filter(|s| !s.trim().is_empty())
                .filter(|s| std::path::Path::new(s).is_file())
        {
            if state.session_id.trim().is_empty() {
                // Keep the session ID already verified at launch.
                let _ = self
                    .db
                    .update_thread_native_session_file(local_tid, Some(&sf), now);
            } else {
                let _ = self.db.update_thread_native_session_with_file(
                    local_tid,
                    Some(&state.session_id),
                    Some(&sf),
                    now,
                );
                self.record_delegation_accepted_for_child(
                    local_tid,
                    NativeAcceptanceEvidence::Pi {
                        session_id: state.session_id,
                        session_file: sf.clone(),
                        rpc_command_id: None,
                    },
                    now,
                );
            }
            self.emit(CoreEvent::NativeSessionFileUpdated {
                thread_id: local_tid.to_string(),
                native_session_file: Some(sf),
            });
        }

        self.settle_running_tools_for_thread(local_tid, now);

        let pi_err_notice = settling.error_message.filter(|s| !s.trim().is_empty());
        if let Some(ref err_msg) = pi_err_notice {
            had_error = true;
            self.persist_and_emit_notice(
                local_tid,
                "pi-turn-err",
                format!("Pi 回合失败：{err_msg}"),
                now,
            );
        }

        let has_pending = self
            .db
            .get_thread_metadata(local_tid, now)
            .ok()
            .flatten()
            .is_some_and(|m| m.has_pending_interactions());
        let final_state = if has_pending {
            ThreadRunState::NeedsAttention
        } else if had_error
            || matches!(
                settling.stop_reason.as_deref(),
                Some("aborted") | Some("error")
            )
        {
            ThreadRunState::Idle
        } else {
            ThreadRunState::Completed
        };
        let _ = self
            .db
            .update_thread_state_and_metrics(local_tid, &final_state, &metrics, now);
        let mut turn_usage_permille: Option<u16> = None;
        if turn_duration_ms.is_some()
            || turn_ttft_ms.is_some()
            || metrics.context_used_tokens.is_some()
            || metrics.context_window_tokens.is_some()
        {
            let mut snap = self
                .db
                .load_thread_usage_metrics(local_tid)
                .ok()
                .flatten()
                .unwrap_or_default();
            if metrics.context_used_tokens.is_some() {
                snap.context_used_tokens = metrics.context_used_tokens;
            }
            if metrics.context_window_tokens.is_some() {
                snap.context_window_tokens = metrics.context_window_tokens;
            }
            snap.recompute_context_permille();
            turn_usage_permille = snap.context_usage_permille;
            if let Some(ttft) = turn_ttft_ms {
                snap.ttft_ms = Some(ttft);
            }
            if let Some(dur) = turn_duration_ms {
                snap.turn_duration_ms = Some(dur);
            }
            snap.data_source = Some("Pi get_session_stats".to_string());
            let _ = self.db.update_thread_usage_metrics(local_tid, &snap);
            self.emit(CoreEvent::ThreadUsageUpdated {
                thread_id: local_tid.to_string(),
                usage: snap,
            });
        }
        // Let the UI observe Running -> final before the phase refresh merges the summary.
        self.emit(CoreEvent::ThreadStateUpdated {
            thread_id: local_tid.to_string(),
            state: final_state,
            turn_metrics: metrics,
        });
        let compact_ok = !had_error
            && !matches!(
                settling.stop_reason.as_deref(),
                Some("aborted") | Some("error")
            );
        self.on_long_session_compaction_finished(local_tid, compact_ok, now);
        if !has_pending {
            let (del_phase, watch_outcome, del_err) =
                if had_error || matches!(settling.stop_reason.as_deref(), Some("error")) {
                    (
                        DelegationPhase::Failed,
                        WatchTerminalOutcome::Failed,
                        pi_err_notice.as_deref().or(Some("Pi 回合执行失败")),
                    )
                } else if matches!(settling.stop_reason.as_deref(), Some("aborted")) {
                    (
                        DelegationPhase::Cancelled,
                        WatchTerminalOutcome::Cancelled,
                        Some("Pi 回合已取消"),
                    )
                } else {
                    (
                        DelegationPhase::Succeeded,
                        WatchTerminalOutcome::Succeeded,
                        None,
                    )
                };
            self.record_delegation_terminal_for_child(local_tid, del_phase, del_err, now);
            self.on_target_thread_terminal(local_tid, watch_outcome, del_err, now);
            self.on_long_session_usage_updated(local_tid, turn_usage_permille, now);
            self.drain_pending_watches_for_parent(local_tid, now);
            self.drain_thread_mailbox_on_idle(local_tid, now);
        }
    }

    /// Gracefully shuts down and detaches a single Pi thread's subprocess and per-thread runtime
    /// state for seamless native session relay (`WO-126`) without affecting any other Pi thread.
    pub(super) fn shutdown_pi_session_for_relay(&mut self, local_tid: &str, now: i64) {
        self.session_credentials
            .revoke_for_thread(local_tid, Some(HarnessKind::Pi));
        if let Some(rx) = self.pi_reclaim_done_rxs.remove(local_tid) {
            let _ = rx.recv_timeout(Duration::from_secs(4));
        }
        if let Some(handle) = self.pi_reclaim_workers.remove(local_tid) {
            let _ = handle.join();
        }
        self.active_pi_turns.remove(local_tid);
        self.clear_child_turn_activity(local_tid);
        self.pi_aborted_turn_tokens.remove(local_tid);
        self.pending_pi_interactions
            .retain(|_, p| p.local_thread_id != local_tid);
        self.pi_last_activity_at.remove(local_tid);
        self.pi_auto_reclaim_blocked_kinds.remove(local_tid);
        self.pi_compacting_threads.remove(local_tid);
        self.pi_lifecycles.remove(local_tid);

        if let Some(mut client) = self.pi_clients.remove(local_tid) {
            let _ = client.cancel_all_pending_extension_ui();
            let _ = client.shutdown(Duration::from_secs(2));
            let _ = self.db.append_journal_event(
                Some(local_tid),
                "pi.thread.seamless_relay_detached",
                &serde_json::json!({ "process_torn_down": true }).to_string(),
                now,
            );
        }
    }

    /// Best-effort aborts any active Pi turn, clears queued prompts, and shuts down the per-session
    /// `PiClient` process tree when archiving `local_tid` (`WO-007`).
    pub(super) fn best_effort_pi_archive_thread(&mut self, local_tid: &str, now: i64) -> bool {
        let active_turn = self.active_pi_turns.remove(local_tid);
        self.clear_child_turn_activity(local_tid);
        if let Some(ref stopped) = active_turn {
            self.pi_aborted_turn_tokens
                .entry(local_tid.to_string())
                .or_default()
                .push_back((stopped.turn_token, stopped.agent_started));
        }
        if let Some(q) = self.pi_lifecycles.get_mut(local_tid) {
            let _ = q.remove_queued_prompts(|p| p.thread.id == local_tid);
        }
        let pending_ids: Vec<String> = self
            .pending_pi_interactions
            .iter()
            .filter(|(_, p)| p.local_thread_id == local_tid)
            .map(|(iid, _)| iid.clone())
            .collect();
        for iid in pending_ids {
            if let Some(pending) = self.pending_pi_interactions.remove(&iid)
                && let Some(client) = self.pi_clients.get(local_tid)
            {
                let _ = client.respond_extension_ui(pending.request.build_cancel_response());
            }
        }
        self.pi_last_activity_at.remove(local_tid);
        self.pi_auto_reclaim_blocked_kinds.remove(local_tid);
        self.pi_compacting_threads.remove(local_tid);
        self.pi_lifecycles.remove(local_tid);

        if let Some(mut client) = self.pi_clients.remove(local_tid) {
            let _ = client.cancel_all_pending_extension_ui();
            if active_turn.is_some() {
                let _ = client.abort();
            }
            let _ = client.shutdown(Duration::from_secs(2));
            let _ = self.db.append_journal_event(
                Some(local_tid),
                "pi.thread.archived",
                &serde_json::json!({ "process_torn_down": true }).to_string(),
                now,
            );
            return true;
        }
        false
    }
}
