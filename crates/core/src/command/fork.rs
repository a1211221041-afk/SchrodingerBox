//! Native thread forking orchestration across Codex (`thread/fork`), Pi (`clone`/`fork`), and
//! `agy` (ACP `session/fork` with persisted `native_message_id`), with explicit `ExcerptFallback`
//!（「摘录新建」）degradation and strict remote-thread / state-isolation boundaries (`V3-19`).

use super::*;

enum NativeForkAttempt {
    Native {
        native_session_id: String,
        native_session_file: Option<String>,
    },
    Fallback {
        reason: String,
    },
}

impl CoreWorker {
    /// Handles [`UiCommand::ForkThread`]: branches a local thread at the current tip or a specific
    /// completed message (`item_seq` / `item_id`), attempting native harness fork first and
    /// explicitly degrading to `ForkMode::ExcerptFallback`（「摘录新建」）when unsupported.
    pub(super) fn handle_fork_thread(
        &mut self,
        source_thread_id: String,
        fork_from_item_seq: Option<i64>,
        fork_from_item_id: Option<String>,
        remote_host_id: Option<String>,
        now: i64,
    ) -> Result<Option<CoreEvent>, String> {
        if remote_host_id
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
        {
            return Err(REMOTE_FORK_UNSUPPORTED_MESSAGE.to_string());
        }

        let source_tid = source_thread_id.trim();
        if source_tid.is_empty() {
            return Err("分叉失败：缺少源会话 ID".to_string());
        }

        let source = self
            .db
            .get_thread_metadata(source_tid, now)
            .map_err(|e| format!("读取源会话元数据失败：{e}"))?
            .ok_or_else(|| format!("未找到源会话：{source_tid}"))?;

        let resolved_seq = match fork_from_item_seq {
            Some(seq) if seq > 0 => Some(seq),
            _ => {
                if let Some(ref item_id) = fork_from_item_id
                    && !item_id.trim().is_empty()
                {
                    self.db
                        .get_transcript_item_seq_by_id(source_tid, item_id.trim())
                        .map_err(|e| format!("解析分叉消息序号失败：{e}"))?
                } else {
                    self.db
                        .get_latest_transcript_seq(source_tid)
                        .map_err(|e| format!("读取源会话最新消息序号失败：{e}"))?
                }
            }
        };

        let inherited_worktree = self
            .db
            .get_thread_worktree(source_tid)
            .map_err(|e| format!("读取源会话 Worktree 元数据失败：{e}"))?;
        let cwd = self
            .db
            .get_thread_working_dir(source_tid)
            .ok()
            .flatten()
            .or_else(|| self.db.get_project_path(&source.workspace_id).ok().flatten())
            .filter(|s| !s.trim().is_empty());

        let attempt = match source.harness {
            HarnessKind::Codex => self.try_native_fork_codex(&source, cwd.as_deref()),
            HarnessKind::Pi => self.try_native_fork_pi(&source, cwd.as_deref()),
            HarnessKind::Agy => self.try_native_fork_agy(&source, resolved_seq, cwd.as_deref()),
        };

        let (fork_mode, native_session_id, native_session_file, fallback_reason) = match attempt {
            NativeForkAttempt::Native {
                native_session_id,
                native_session_file,
            } => (
                ForkMode::Native,
                Some(native_session_id),
                native_session_file,
                None,
            ),
            NativeForkAttempt::Fallback { reason } => {
                (ForkMode::ExcerptFallback, None, None, Some(reason))
            }
        };

        let fork_info = ThreadForkInfo {
            forked_from_thread_id: Some(source.id.clone()),
            forked_from_item_seq: resolved_seq,
            forked_from_title: source.title.clone(),
            fork_mode,
            fallback_reason: fallback_reason.clone(),
        };

        let excerpt_draft_text = if fork_mode == ForkMode::ExcerptFallback {
            let excerpt_msgs = self
                .db
                .read_fork_excerpt_messages(
                    source_tid,
                    resolved_seq,
                    DEFAULT_FORK_EXCERPT_MAX_MESSAGES,
                )
                .unwrap_or_default();
            Some(build_fork_excerpt_context_prefix(
                &source.title,
                resolved_seq,
                fallback_reason.as_deref(),
                &excerpt_msgs,
                DEFAULT_FORK_EXCERPT_MAX_BYTES,
            ))
        } else {
            None
        };

        let new_thread = self
            .db
            .create_forked_thread(
                &source,
                &fork_info,
                native_session_id.as_deref(),
                native_session_file.as_deref(),
                inherited_worktree.as_ref(),
                excerpt_draft_text.as_deref(),
                now,
            )
            .map_err(|e| format!("持久化分叉会话失败：{e}"))?;

        let journal_payload = serde_json::json!({
            "source_thread_id": source.id,
            "forked_from_item_seq": resolved_seq,
            "harness": source.harness.code(),
            "fork_mode": fork_mode.code(),
            "native_session_id": new_thread.native_session_id,
            "fallback_reason": fallback_reason,
        });
        let _ = self.db.append_journal_event(
            Some(&new_thread.id),
            "thread.forked",
            &journal_payload.to_string(),
            now,
        );

        Ok(Some(CoreEvent::ThreadForked {
            thread: new_thread,
            fork_info,
            excerpt_draft_text,
            worktree: inherited_worktree,
        }))
    }

    fn try_native_fork_codex(
        &mut self,
        source: &ThreadSummary,
        cwd: Option<&str>,
    ) -> NativeForkAttempt {
        let Some(source_native_sid) = source
            .native_session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            return NativeForkAttempt::Fallback {
                reason: "源 Codex 会话尚未建立原生会话 ID，已降级为摘录新建".to_string(),
            };
        };
        if self.codex_factory.is_none() {
            return NativeForkAttempt::Fallback {
                reason: "Codex 适配器未启用，已降级为摘录新建".to_string(),
            };
        }
        let client = match self.ensure_codex_client() {
            Ok(c) => c,
            Err(err) => {
                return NativeForkAttempt::Fallback {
                    reason: format!("启动 Codex 进程失败（{err}），已降级为摘录新建"),
                };
            }
        };
        let skip_permissions = source
            .permission_mode
            .as_deref()
            .is_some_and(crate::model::AgyModeOption::is_skip_permissions_delegation_mode);
        let (approval_policy, sandbox) = if skip_permissions {
            (
                Some("never".to_string()),
                Some("danger-full-access".to_string()),
            )
        } else {
            (
                Some("on-request".to_string()),
                Some("workspace-write".to_string()),
            )
        };
        let req = ThreadForkRequest {
            thread_id: source_native_sid,
            cwd: cwd.map(str::to_string),
            model: source.model_id.clone(),
            approval_policy,
            sandbox,
            dynamic_tools: default_workbench_dynamic_tools(),
        };
        match client.thread_fork(&req) {
            Ok(res) if !res.thread_id.trim().is_empty() => NativeForkAttempt::Native {
                native_session_id: res.thread_id,
                native_session_file: None,
            },
            Ok(_) => NativeForkAttempt::Fallback {
                reason: "Codex thread/fork 返回空会话 ID，已降级为摘录新建".to_string(),
            },
            Err(err) if is_codex_fork_unsupported_error(&err) => NativeForkAttempt::Fallback {
                reason: format!("当前 Codex 运行时不支持原生 thread/fork（{err}），已降级为摘录新建"),
            },
            Err(err) => NativeForkAttempt::Fallback {
                reason: format!("Codex 原生 thread/fork 失败（{err}），已降级为摘录新建"),
            },
        }
    }

    fn try_native_fork_pi(
        &mut self,
        source: &ThreadSummary,
        cwd: Option<&str>,
    ) -> NativeForkAttempt {
        let Some(ref factory) = self.pi_factory else {
            return NativeForkAttempt::Fallback {
                reason: "Pi RPC 适配器未启用，已降级为摘录新建".to_string(),
            };
        };
        let source_session_file = self
            .db
            .get_thread_native_session_file(&source.id)
            .ok()
            .flatten()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let Some(source_file) = source_session_file else {
            return NativeForkAttempt::Fallback {
                reason: "源 Pi 会话缺少原生 JSONL v3 会话文件，已降级为摘录新建".to_string(),
            };
        };

        let source_path = PathBuf::from(&source_file);
        if let Err(err) = inspect_pi_session_file(
            &source_path,
            source.native_session_id.as_deref(),
            cwd,
        ) {
            return NativeForkAttempt::Fallback {
                reason: format!("校验源 Pi JSONL v3 会话文件失败（{err}），已降级为摘录新建"),
            };
        }

        // Launch an isolated ephemeral Pi process against the source JSONL file so the source
        // thread's live Pi client (if any) and original JSONL file remain completely untouched.
        let temp_tid = format!("fork-probe-{}", source.id);
        let req = PiSessionLaunchRequest {
            local_thread_id: temp_tid,
            cwd: cwd.map(PathBuf::from),
            session_file: Some(source_path),
            append_system_prompt: Some(workbench_cli_system_instructions().to_string()),
            env: Vec::new(),
        };
        let mut client = match factory(&req) {
            Ok(c) => c,
            Err(err) => {
                return NativeForkAttempt::Fallback {
                    reason: format!("启动 Pi 分叉进程失败（{err}），已降级为摘录新建"),
                };
            }
        };

        let clone_res = client.clone_session();
        let _ = client.shutdown(Duration::from_secs(2));

        match clone_res {
            Ok(res) if res.cancelled => NativeForkAttempt::Fallback {
                reason: "Pi 原生 clone 被扩展取消，已降级为摘录新建".to_string(),
            },
            Ok(res) => {
                let Some(new_sid) = res
                    .session_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                else {
                    return NativeForkAttempt::Fallback {
                        reason: "Pi clone 未返回新的 sessionId，已降级为摘录新建".to_string(),
                    };
                };
                let new_file = res
                    .session_file
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                // Hard safety guard: never bind the fork to the original JSONL file path or ID.
                if new_file
                    .as_deref()
                    .is_some_and(|nf| nf.eq_ignore_ascii_case(&source_file))
                {
                    return NativeForkAttempt::Fallback {
                        reason: "Pi clone 未生成独立的新会话文件，已降级为摘录新建".to_string(),
                    };
                }
                NativeForkAttempt::Native {
                    native_session_id: new_sid,
                    native_session_file: new_file,
                }
            }
            Err(err) if is_pi_fork_unsupported_error(&err) => NativeForkAttempt::Fallback {
                reason: format!("当前 Pi 运行时或会话不支持原生 clone（{err}），已降级为摘录新建"),
            },
            Err(err) => NativeForkAttempt::Fallback {
                reason: format!("Pi 原生 clone 失败（{err}），已降级为摘录新建"),
            },
        }
    }

    fn try_native_fork_agy(
        &mut self,
        source: &ThreadSummary,
        fork_item_seq: Option<i64>,
        cwd: Option<&str>,
    ) -> NativeForkAttempt {
        let Some(source_native_sid) = source
            .native_session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            return NativeForkAttempt::Fallback {
                reason: "源 agy 会话尚未建立原生 sessionId，已降级为摘录新建".to_string(),
            };
        };
        let Some(ref factory) = self.agy_factory else {
            return NativeForkAttempt::Fallback {
                reason: "agy ACP 适配器未启用，已降级为摘录新建".to_string(),
            };
        };

        let cwd_str = cwd
            .map(str::to_string)
            .unwrap_or_else(|| {
                std::env::current_dir()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|_| ".".to_string())
            });
        let native_message_id = self
            .db
            .get_transcript_item_native_message_id(&source.id, fork_item_seq)
            .ok()
            .flatten();

        // Spawn an isolated ephemeral agy ACP process for `session/fork` so the source thread's
        // live agy session, background tasks, and wake observers remain untouched & non-inherited.
        let req = AgySessionLaunchRequest {
            local_thread_id: format!("fork-probe-{}", source.id),
            cwd: Some(PathBuf::from(&cwd_str)),
            env: Vec::new(),
            require_skip_permissions: source
                .permission_mode
                .as_deref()
                .is_some_and(crate::model::AgyModeOption::is_dangerously_skip_permissions_mode_id),
        };
        let mut client = match factory(&req) {
            Ok(c) => c,
            Err(err) => {
                return NativeForkAttempt::Fallback {
                    reason: format!("启动 agy ACP 分叉进程失败（{err}），已降级为摘录新建"),
                };
            }
        };

        let init = match client.initialize() {
            Ok(res) => res,
            Err(err) => {
                let _ = client.shutdown(Duration::from_secs(2));
                return NativeForkAttempt::Fallback {
                    reason: format!("agy ACP 初始化失败（{err}），已降级为摘录新建"),
                };
            }
        };

        if init.supports_fork_session == Some(false) {
            let _ = client.shutdown(Duration::from_secs(2));
            return NativeForkAttempt::Fallback {
                reason: "当前 agy ACP 进程明确声明不支持 session/fork，已降级为摘录新建"
                    .to_string(),
            };
        }

        let fork_res = client.session_fork(
            &source_native_sid,
            &cwd_str,
            native_message_id.as_deref(),
            &[],
            Some(workbench_cli_system_instructions()),
        );
        let _ = client.shutdown(Duration::from_secs(2));

        match fork_res {
            Ok(opened) if !opened.session_id.trim().is_empty() => NativeForkAttempt::Native {
                native_session_id: opened.session_id,
                native_session_file: None,
            },
            Ok(_) => NativeForkAttempt::Fallback {
                reason: "agy session/fork 返回空 sessionId，已降级为摘录新建".to_string(),
            },
            Err(err) if is_agy_fork_unsupported_error(&err) => NativeForkAttempt::Fallback {
                reason: format!("当前 agy ACP 运行时不支持 session/fork（{err}），已降级为摘录新建"),
            },
            Err(err) => NativeForkAttempt::Fallback {
                reason: format!("agy session/fork 失败（{err}），已降级为摘录新建"),
            },
        }
    }
}
