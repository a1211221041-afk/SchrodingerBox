//! Remote session/Codex tool dispatch, completion handling, and cross-host delegation reconciliation.

use super::*;

impl CoreWorker {
    pub(super) fn try_dispatch_remote_session_tool(
        &mut self,
        caller_thread_id: &str,
        caller_principal: &str,
        command: SessionControlCommand,
        arguments: &serde_json::Value,
        reply_tx: ControlOneshotSender<Result<ControlResponse, ControlError>>,
        now: i64,
    ) -> Option<ControlOneshotSender<Result<ControlResponse, ControlError>>> {
        let Some(caller_meta) = self
            .db
            .get_thread_metadata(caller_thread_id, now)
            .ok()
            .flatten()
        else {
            return Some(reply_tx);
        };
        let caller = VerifiedToolCaller::for_session(
            caller_thread_id.to_string(),
            caller_meta.workspace_id,
            caller_principal.to_string(),
        );
        let tool_name = match command {
            SessionControlCommand::DelegateStart => "delegate_start",
            SessionControlCommand::ThreadRead => "thread_read",
            SessionControlCommand::ThreadSend => "thread_send",
            SessionControlCommand::ThreadCancel => "thread_cancel",
            SessionControlCommand::ThreadWatch => "thread_watch",
            SessionControlCommand::ThreadStatus | SessionControlCommand::ThreadWatches => {
                return Some(reply_tx);
            }
        };
        if !self.is_remote_tool_invocation(tool_name, arguments) {
            return Some(reply_tx);
        }
        self.dispatch_remote_tool_async(
            &caller,
            tool_name,
            arguments,
            RemoteToolReplyTarget::SessionControl(reply_tx),
            now,
        );
        None
    }

    pub(super) fn try_dispatch_remote_codex_tool(
        &mut self,
        caller: &VerifiedToolCaller,
        tool: &str,
        arguments: &serde_json::Value,
        rpc: CodexRpcHandle,
        request_key: String,
        now: i64,
    ) -> bool {
        if !self.is_remote_tool_invocation(tool, arguments) {
            return false;
        }
        self.dispatch_remote_tool_async(
            caller,
            tool,
            arguments,
            RemoteToolReplyTarget::CodexDynamicTool { rpc, request_key },
            now,
        );
        true
    }

    fn is_remote_tool_invocation(&self, tool: &str, arguments: &serde_json::Value) -> bool {
        let local_id = self.host_identity.host_id();
        match tool {
            "delegate_start" => arguments
                .get("target_host_id")
                .or_else(|| arguments.get("host_id"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|h| !h.is_empty() && !h.eq_ignore_ascii_case("local"))
                .is_some_and(|h| h != local_id),
            "thread_read" | "thread_send" | "thread_watch" => {
                resolve_thread_target_with_optional_host(arguments)
                    .ok()
                    .and_then(|t| t.host_id)
                    .is_some_and(|h| h != local_id)
            }
            "thread_cancel" => {
                let explicit_host = arguments
                    .get("target_host_id")
                    .or_else(|| arguments.get("host_id"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|h| !h.is_empty() && !h.eq_ignore_ascii_case("local"))
                    .map(str::to_string);
                let uri_host = arguments
                    .get("thread_id")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|raw| parse_thread_reference_target(raw).ok())
                    .and_then(|t| t.host_id);
                explicit_host.or(uri_host).is_some_and(|h| h != local_id)
            }
            _ => false,
        }
    }

    fn dispatch_remote_tool_async(
        &mut self,
        caller: &VerifiedToolCaller,
        tool: &str,
        arguments: &serde_json::Value,
        reply_target: RemoteToolReplyTarget,
        now: i64,
    ) {
        match tool {
            "delegate_start" => {
                // Step 1: Register locally (`Registered`) with `(caller_principal, request_id)` + `payload_hash`.
                let base_resp = execute_dynamic_tool_call(
                    &mut self.db,
                    caller,
                    "delegate_start",
                    arguments,
                    now,
                );
                if !base_resp.success {
                    self.send_remote_tool_reply(reply_target, base_resp);
                    return;
                }
                let Some(body) = base_resp.content_items.first().and_then(|item| match item {
                    CodexDynamicToolOutputItem::InputText { text } => {
                        serde_json::from_str::<serde_json::Value>(text).ok()
                    }
                }) else {
                    self.send_remote_tool_reply(reply_target, base_resp);
                    return;
                };
                if body
                    .get("deduplicated")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false)
                {
                    self.send_remote_tool_reply(reply_target, base_resp);
                    return;
                }
                let Some(del_val) = body.get("delegation") else {
                    self.send_remote_tool_reply(reply_target, base_resp);
                    return;
                };
                let Ok(local_rec) = serde_json::from_value::<DelegationRecord>(del_val.clone())
                else {
                    self.send_remote_tool_reply(reply_target, base_resp);
                    return;
                };
                let Some(target_host_id) = local_rec.target_host_id.clone() else {
                    self.send_remote_tool_reply(reply_target, base_resp);
                    return;
                };
                let dial_target = match self.peer_dial_target_for_host(&target_host_id) {
                    Ok(t) => t,
                    Err(err) => {
                        let _ = mark_terminal(
                            &mut self.db,
                            &local_rec.id,
                            DelegationPhase::Failed,
                            None,
                            Some(&err.message),
                            now,
                        );
                        self.send_remote_tool_reply(
                            reply_target,
                            CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                                "ok": false,
                                "status_code": err.status_code,
                                "error": err.code,
                                "message": err.message,
                                "caller_thread_id": caller.thread_id,
                                "host_id": target_host_id,
                                "delegation_id": local_rec.id,
                            })),
                        );
                        return;
                    }
                };

                // Step 2: Transition local delegation `Registered -> Dispatching` BEFORE network I/O.
                if let Err(err) = mark_dispatching(&mut self.db, &local_rec.id, None, now) {
                    self.send_remote_tool_reply(
                        reply_target,
                        CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                            "ok": false,
                            "status_code": err.status_code(),
                            "error": err.to_string(),
                            "caller_thread_id": caller.thread_id,
                        })),
                    );
                    return;
                }

                let watch_opt = parse_delegate_watch_option(arguments).ok().flatten();
                let prompt = arguments
                    .get("prompt")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let (model_id, thinking_level) = parse_delegate_model_and_thinking(arguments)
                    .unwrap_or((None, None));

                let rpc_params = RemoteDelegateStartParams {
                    request_id: local_rec.request_id.clone(),
                    payload_hash: Some(local_rec.payload_hash.clone()),
                    shared_workspace_id: local_rec.workspace_id.clone(),
                    harness: local_rec.harness,
                    prompt,
                    parent_thread_id: Some(caller.thread_id.clone()),
                    model_id,
                    thinking_level,
                    references: Vec::new(),
                    watch: watch_opt.is_some(),
                    watch_timeout_ms: watch_opt.flatten(),
                    worktree_branch: local_rec.worktree_branch.clone(),
                    worktree_base_ref: local_rec.worktree_base_ref.clone(),
                };

                let connector = self.peer_mtls_connector();
                let tx = self.async_result_tx.clone();
                let peer_shared = Arc::clone(&self.peer_shared);
                let caller_tid = caller.thread_id.clone();
                let caller_principal = caller.caller_principal.clone();
                let local_del_id = local_rec.id;
                let rt = self.peer_net.handle();
                rt.spawn(async move {
                    let result = async {
                        let client = connect_peer_and_report_transport(
                            &connector,
                            &dial_target,
                            &peer_shared,
                            &tx,
                        )
                        .await?;
                        client.delegate_start(&rpc_params).await
                    }
                    .await;
                    let _ = tx.send(WorkerAsyncResult::RemoteDelegateStartFinished {
                        local_delegation_id: local_del_id,
                        target_host_id,
                        caller_thread_id: caller_tid,
                        caller_principal,
                        watch_opt,
                        result,
                        reply_target,
                    });
                });
            }
            "thread_read" => {
                let parsed = match resolve_thread_target_with_optional_host(arguments) {
                    Ok(t) => t,
                    Err(msg) => {
                        self.send_remote_tool_reply(
                            reply_target,
                            CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                                "ok": false,
                                "status_code": 400,
                                "error": "invalid_arguments",
                                "message": msg,
                                "caller_thread_id": caller.thread_id,
                            })),
                        );
                        return;
                    }
                };
                let host_id = parsed.host_id.unwrap_or_default();
                let dial_target = match self.peer_dial_target_for_host(&host_id) {
                    Ok(t) => t,
                    Err(err) => {
                        let status = if err.code == "remote_host_offline" {
                            501
                        } else {
                            err.status_code
                        };
                        self.send_remote_tool_reply(
                            reply_target,
                            CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                                "ok": false,
                                "status_code": status,
                                "error": err.code,
                                "message": err.message,
                                "caller_thread_id": caller.thread_id,
                                "host_id": host_id,
                                "thread_id": parsed.thread_id,
                            })),
                        );
                        return;
                    }
                };
                let (pinned_seq, expected_sha256) = match parse_thread_read_pin_args(arguments) {
                    Ok(pair) => pair,
                    Err(msg) => {
                        self.send_remote_tool_reply(
                            reply_target,
                            CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                                "ok": false,
                                "status_code": 400,
                                "error": "invalid_arguments",
                                "message": msg,
                                "caller_thread_id": caller.thread_id,
                            })),
                        );
                        return;
                    }
                };
                let rpc_params = ReadRemoteThreadParams {
                    shared_workspace_id: arguments
                        .get("shared_workspace_id")
                        .or_else(|| arguments.get("workspace_id"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                    thread_id: parsed.thread_id.clone(),
                    view: arguments
                        .get("view")
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("result")
                        .to_string(),
                    at_seq: pinned_seq,
                    cursor_seq: None,
                    expected_sha256,
                    before_seq: arguments.get("before_seq").and_then(serde_json::Value::as_i64),
                    after_seq: arguments.get("after_seq").and_then(serde_json::Value::as_i64),
                    limit: arguments
                        .get("limit")
                        .and_then(serde_json::Value::as_u64)
                        .and_then(|v| usize::try_from(v).ok()),
                    max_bytes: arguments
                        .get("max_bytes")
                        .and_then(serde_json::Value::as_u64)
                        .and_then(|v| usize::try_from(v).ok()),
                };
                let connector = self.peer_mtls_connector();
                let tx = self.async_result_tx.clone();
                let peer_shared = Arc::clone(&self.peer_shared);
                let caller_tid = caller.thread_id.clone();
                let caller_principal = caller.caller_principal.clone();
                let tid = parsed.thread_id;
                let rt = self.peer_net.handle();
                rt.spawn(async move {
                    let result = async {
                        let client = connect_peer_and_report_transport(
                            &connector,
                            &dial_target,
                            &peer_shared,
                            &tx,
                        )
                        .await?;
                        client.read_thread(&rpc_params).await
                    }
                    .await;
                    let _ = tx.send(WorkerAsyncResult::RemoteSimpleToolFinished {
                        caller_thread_id: caller_tid,
                        caller_principal,
                        host_id,
                        thread_id: Some(tid),
                        watch_registration: None,
                        result,
                        reply_target,
                    });
                });
            }
            "thread_send" => {
                let parsed = match resolve_thread_target_with_optional_host(arguments) {
                    Ok(t) => t,
                    Err(msg) => {
                        self.send_remote_tool_reply(
                            reply_target,
                            CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                                "ok": false,
                                "status_code": 400,
                                "error": "invalid_arguments",
                                "message": msg,
                                "caller_thread_id": caller.thread_id,
                            })),
                        );
                        return;
                    }
                };
                let host_id = parsed.host_id.unwrap_or_default();
                let message = arguments
                    .get("message")
                    .or_else(|| arguments.get("prompt"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let dial_target = match self.peer_dial_target_for_host(&host_id) {
                    Ok(t) => t,
                    Err(err) => {
                        self.send_remote_tool_reply(
                            reply_target,
                            CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                                "ok": false,
                                "status_code": err.status_code,
                                "error": err.code,
                                "message": err.message,
                                "caller_thread_id": caller.thread_id,
                                "host_id": host_id,
                                "thread_id": parsed.thread_id,
                            })),
                        );
                        return;
                    }
                };
                let rpc_params = RemoteThreadSendParams {
                    shared_workspace_id: arguments
                        .get("shared_workspace_id")
                        .or_else(|| arguments.get("workspace_id"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                    thread_id: parsed.thread_id.clone(),
                    message,
                    annotations: Vec::new(),
                };
                let connector = self.peer_mtls_connector();
                let tx = self.async_result_tx.clone();
                let peer_shared = Arc::clone(&self.peer_shared);
                let caller_tid = caller.thread_id.clone();
                let caller_principal = caller.caller_principal.clone();
                let tid = parsed.thread_id;
                let rt = self.peer_net.handle();
                rt.spawn(async move {
                    let result = async {
                        let client = connect_peer_and_report_transport(
                            &connector,
                            &dial_target,
                            &peer_shared,
                            &tx,
                        )
                        .await?;
                        client.thread_send(&rpc_params).await
                    }
                    .await;
                    let _ = tx.send(WorkerAsyncResult::RemoteSimpleToolFinished {
                        caller_thread_id: caller_tid,
                        caller_principal,
                        host_id,
                        thread_id: Some(tid),
                        watch_registration: None,
                        result,
                        reply_target,
                    });
                });
            }
            "thread_cancel" => {
                let explicit_host = arguments
                    .get("target_host_id")
                    .or_else(|| arguments.get("host_id"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let parsed_tid = arguments
                    .get("thread_id")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|raw| parse_thread_reference_target(raw).ok());
                let host_id = explicit_host
                    .or_else(|| parsed_tid.as_ref().and_then(|p| p.host_id.clone()))
                    .unwrap_or_default();
                let dial_target = match self.peer_dial_target_for_host(&host_id) {
                    Ok(t) => t,
                    Err(err) => {
                        self.send_remote_tool_reply(
                            reply_target,
                            CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                                "ok": false,
                                "status_code": err.status_code,
                                "error": err.code,
                                "message": err.message,
                                "caller_thread_id": caller.thread_id,
                                "host_id": host_id,
                            })),
                        );
                        return;
                    }
                };
                let rpc_params = RemoteThreadCancelParams {
                    shared_workspace_id: arguments
                        .get("shared_workspace_id")
                        .or_else(|| arguments.get("workspace_id"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                    delegation_id: arguments
                        .get("delegation_id")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string),
                    request_id: arguments
                        .get("request_id")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string),
                    thread_id: parsed_tid.as_ref().map(|p| p.thread_id.clone()),
                    reason: arguments
                        .get("reason")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string),
                };
                let connector = self.peer_mtls_connector();
                let tx = self.async_result_tx.clone();
                let peer_shared = Arc::clone(&self.peer_shared);
                let caller_tid = caller.thread_id.clone();
                let caller_principal = caller.caller_principal.clone();
                let tid_opt = rpc_params.thread_id.clone();
                let rt = self.peer_net.handle();
                rt.spawn(async move {
                    let result = async {
                        let client = connect_peer_and_report_transport(
                            &connector,
                            &dial_target,
                            &peer_shared,
                            &tx,
                        )
                        .await?;
                        client.thread_cancel(&rpc_params).await
                    }
                    .await;
                    let _ = tx.send(WorkerAsyncResult::RemoteSimpleToolFinished {
                        caller_thread_id: caller_tid,
                        caller_principal,
                        host_id,
                        thread_id: tid_opt,
                        watch_registration: None,
                        result,
                        reply_target,
                    });
                });
            }
            "thread_watch" => {
                let parsed = match resolve_thread_target_with_optional_host(arguments) {
                    Ok(t) => t,
                    Err(msg) => {
                        self.send_remote_tool_reply(
                            reply_target,
                            CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                                "ok": false,
                                "status_code": 400,
                                "error": "invalid_arguments",
                                "message": msg,
                                "caller_thread_id": caller.thread_id,
                            })),
                        );
                        return;
                    }
                };
                let host_id = parsed.host_id.unwrap_or_default();
                let dial_target = match self.peer_dial_target_for_host(&host_id) {
                    Ok(t) => t,
                    Err(err) => {
                        self.send_remote_tool_reply(
                            reply_target,
                            CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                                "ok": false,
                                "status_code": err.status_code,
                                "error": err.code,
                                "message": err.message,
                                "caller_thread_id": caller.thread_id,
                                "host_id": host_id,
                                "thread_id": parsed.thread_id,
                            })),
                        );
                        return;
                    }
                };
                let notify_tid = arguments
                    .get("notify_thread_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| caller.thread_id.clone());
                let timeout_ms = arguments
                    .get("timeout_ms")
                    .or_else(|| arguments.get("watch_timeout_ms"))
                    .and_then(serde_json::Value::as_i64);
                let del_req_id = arguments
                    .get("delegation_request_id")
                    .or_else(|| arguments.get("delegation_id"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);

                let rpc_params = RemoteWatchRegisterParams {
                    shared_workspace_id: arguments
                        .get("shared_workspace_id")
                        .or_else(|| arguments.get("workspace_id"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                    target_thread_id: parsed.thread_id.clone(),
                    notify_thread_id: notify_tid.clone(),
                    delegation_request_id: del_req_id.clone(),
                    timeout_ms,
                };
                let local_reg = RemoteWatchLocalRegistration {
                    target_host_id: host_id.clone(),
                    target_thread_id: parsed.thread_id.clone(),
                    notify_thread_id: notify_tid,
                    delegation_request_id: del_req_id,
                    timeout_ms,
                };
                let connector = self.peer_mtls_connector();
                let tx = self.async_result_tx.clone();
                let peer_shared = Arc::clone(&self.peer_shared);
                let caller_tid = caller.thread_id.clone();
                let caller_principal = caller.caller_principal.clone();
                let tid = parsed.thread_id;
                let rt = self.peer_net.handle();
                rt.spawn(async move {
                    let result = async {
                        let client = connect_peer_and_report_transport(
                            &connector,
                            &dial_target,
                            &peer_shared,
                            &tx,
                        )
                        .await?;
                        let resp = client.watch_register(&rpc_params).await?;
                        serde_json::to_value(resp)
                            .map_err(|e| PeerRpcError::new(500, "encode_error", e.to_string()))
                    }
                    .await;
                    let _ = tx.send(WorkerAsyncResult::RemoteSimpleToolFinished {
                        caller_thread_id: caller_tid,
                        caller_principal,
                        host_id,
                        thread_id: Some(tid),
                        watch_registration: Some(local_reg),
                        result,
                        reply_target,
                    });
                });
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn finish_remote_delegate_start(
        &mut self,
        local_delegation_id: &str,
        target_host_id: &str,
        caller_thread_id: &str,
        caller_principal: &str,
        watch_opt: Option<Option<i64>>,
        result: Result<RemoteDelegateStartResponse, PeerRpcError>,
        reply_target: RemoteToolReplyTarget,
        now: i64,
    ) {
        match result {
            Ok(remote_resp) => {
                let remote_child_tid = remote_resp
                    .child_thread_id
                    .clone()
                    .or_else(|| remote_resp.delegation.child_thread_id.clone());
                if let Some(ref child_tid) = remote_child_tid {
                    let evidence = NativeAcceptanceEvidence::RemotePeer {
                        target_host_id: target_host_id.to_string(),
                        remote_delegation_id: remote_resp.delegation.id.clone(),
                        remote_child_thread_id: child_tid.clone(),
                    };
                    let _ = mark_accepted(
                        &mut self.db,
                        local_delegation_id,
                        Some(child_tid),
                        &evidence,
                        now,
                    );
                    if remote_resp.delegation.phase.is_terminal() {
                        let _ = mark_terminal(
                            &mut self.db,
                            local_delegation_id,
                            remote_resp.delegation.phase,
                            remote_resp.delegation.result_cursor_seq,
                            remote_resp.delegation.error_message.as_deref(),
                            now,
                        );
                    }
                }
                let mut watch_json: Option<serde_json::Value> = None;
                if let (Some(timeout_ms), Some(child_tid)) = (watch_opt, &remote_child_tid) {
                    let initial_terminal = WatchTerminalOutcome::from_delegation_phase(
                        remote_resp.delegation.phase,
                    )
                    .map(|outcome| InitialTerminalSnapshot {
                        outcome,
                        result_cursor_seq: remote_resp.delegation.result_cursor_seq,
                        failure_reason: remote_resp.delegation.error_message.clone(),
                    });
                    let wreq = RegisterWatchRequest {
                        delegation_request_id: Some(local_delegation_id.to_string()),
                        target_thread_id: child_tid.clone(),
                        target_host_id: Some(target_host_id.to_string()),
                        notify_thread_id: caller_thread_id.to_string(),
                        timeout_ms,
                    };
                    if let Ok(outcome) =
                        register_watch(&mut self.db, &wreq, initial_terminal.as_ref(), now)
                    {
                        let rec = outcome.record().clone();
                        watch_json = serde_json::to_value(&rec).ok();
                        if rec.state == WatchState::PendingDelivery {
                            self.drain_pending_watches_for_parent(caller_thread_id, now);
                        }
                    }
                }
                let local_rec = get_delegation(&self.db, local_delegation_id)
                    .ok()
                    .flatten();
                let mut payload = serde_json::json!({
                    "ok": true,
                    "deduplicated": remote_resp.deduplicated,
                    "caller_thread_id": caller_thread_id,
                    "caller_principal": caller_principal,
                    "target_host_id": target_host_id,
                    "remote_child_thread_id": remote_child_tid,
                    "delegation": local_rec,
                    "remote_delegation": remote_resp.delegation,
                });
                if let Some(w) = watch_json {
                    payload["watch"] = w;
                }
                self.send_remote_tool_reply(
                    reply_target,
                    CodexDynamicToolCallResponse::ok_json(&payload),
                );
            }
            Err(err) => {
                // Definitive 4xx policy/conflict rejections prove the remote peer rejected the
                // request without starting a turn; transport errors leave the record in
                // `Dispatching` for explicit post-reconnect `delegate_reconcile` (NEVER auto-retry).
                if (400..500).contains(&err.status_code) {
                    let _ = mark_terminal(
                        &mut self.db,
                        local_delegation_id,
                        DelegationPhase::Failed,
                        None,
                        Some(&err.to_string()),
                        now,
                    );
                }
                let local_rec = get_delegation(&self.db, local_delegation_id)
                    .ok()
                    .flatten();
                self.send_remote_tool_reply(
                    reply_target,
                    CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                        "ok": false,
                        "status_code": err.status_code,
                        "error": err.code,
                        "message": err.message,
                        "caller_thread_id": caller_thread_id,
                        "caller_principal": caller_principal,
                        "target_host_id": target_host_id,
                        "delegation": local_rec,
                    })),
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn finish_remote_simple_tool(
        &mut self,
        caller_thread_id: &str,
        caller_principal: &str,
        host_id: &str,
        thread_id: Option<&str>,
        watch_registration: Option<RemoteWatchLocalRegistration>,
        result: Result<serde_json::Value, PeerRpcError>,
        reply_target: RemoteToolReplyTarget,
        now: i64,
    ) {
        match result {
            Ok(mut body) => {
                if let Some(reg) = watch_registration
                    && let Ok(remote_watch) =
                        serde_json::from_value::<RemoteWatchRegisterResponse>(body.clone())
                {
                    let initial_terminal = if remote_watch.already_terminal {
                        Some(InitialTerminalSnapshot {
                            outcome: remote_watch
                                .outcome
                                .unwrap_or(WatchTerminalOutcome::Succeeded),
                            result_cursor_seq: remote_watch.result_cursor_seq,
                            failure_reason: remote_watch.failure_reason.clone(),
                        })
                    } else {
                        None
                    };
                    let wreq = RegisterWatchRequest {
                        delegation_request_id: reg.delegation_request_id,
                        target_thread_id: reg.target_thread_id,
                        target_host_id: Some(reg.target_host_id),
                        notify_thread_id: reg.notify_thread_id.clone(),
                        timeout_ms: reg.timeout_ms,
                    };
                    if let Ok(outcome) =
                        register_watch(&mut self.db, &wreq, initial_terminal.as_ref(), now)
                    {
                        let rec = outcome.record().clone();
                        if rec.state == WatchState::PendingDelivery {
                            self.drain_pending_watches_for_parent(&reg.notify_thread_id, now);
                        }
                        if let Some(obj) = body.as_object_mut() {
                            obj.insert("ok".into(), serde_json::json!(true));
                            obj.insert(
                                "watch".into(),
                                serde_json::to_value(rec).unwrap_or_else(|_| serde_json::json!({})),
                            );
                        }
                    }
                }
                if let Some(obj) = body.as_object_mut() {
                    obj.entry("ok".to_string())
                        .or_insert_with(|| serde_json::json!(true));
                    obj.insert(
                        "caller_thread_id".into(),
                        serde_json::json!(caller_thread_id),
                    );
                    obj.insert(
                        "caller_principal".into(),
                        serde_json::json!(caller_principal),
                    );
                }
                self.send_remote_tool_reply(
                    reply_target,
                    CodexDynamicToolCallResponse::ok_json(&body),
                );
            }
            Err(err) => {
                self.send_remote_tool_reply(
                    reply_target,
                    CodexDynamicToolCallResponse::err_json(&serde_json::json!({
                        "ok": false,
                        "status_code": err.status_code,
                        "error": err.code,
                        "message": err.message,
                        "caller_thread_id": caller_thread_id,
                        "caller_principal": caller_principal,
                        "host_id": host_id,
                        "thread_id": thread_id,
                    })),
                );
            }
        }
    }

    fn send_remote_tool_reply(
        &mut self,
        reply_target: RemoteToolReplyTarget,
        response: CodexDynamicToolCallResponse,
    ) {
        match reply_target {
            RemoteToolReplyTarget::SessionControl(tx) => {
                let reply = session_reply_from_dynamic_tool_response(response);
                let _ = tx.send(Ok(ControlResponse::SessionToolResult(reply)));
            }
            RemoteToolReplyTarget::CodexDynamicTool { rpc, request_key } => {
                self.send_codex_dynamic_tool_reply(&rpc, &request_key, &response);
            }
        }
    }

    pub(super) fn dispatch_reconcile_remote_delegations(&mut self, host_id: &str, _now: i64) {
        let trimmed_host = host_id.trim().to_string();
        let dial_target = match self.peer_dial_target_for_host(&trimmed_host) {
            Ok(t) => t,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: format!("ReconcileRemoteDelegations({trimmed_host})"),
                    message: err.to_string(),
                });
                return;
            }
        };
        let in_flight: Vec<DelegationRecord> = list_delegations(
            &self.db,
            &DelegationListFilter {
                parent_thread_id: None,
                child_thread_id: None,
                phase: Some(DelegationPhase::Dispatching),
                limit: Some(100),
            },
        )
        .unwrap_or_default()
        .into_iter()
        .filter(|rec| rec.target_host_id.as_deref() == Some(trimmed_host.as_str()))
        .collect();

        if in_flight.is_empty() {
            self.emit(CoreEvent::RemoteDelegationsReconciled {
                host_id: trimmed_host,
                updated: Vec::new(),
            });
            return;
        }

        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        let rt = self.peer_net.handle();
        rt.spawn(async move {
            let client = match connect_peer_and_report_transport(
                &connector,
                &dial_target,
                &peer_shared,
                &tx,
            )
            .await
            {
                Ok(c) => c,
                Err(err) => {
                    let entries = in_flight
                        .into_iter()
                        .map(|r| (r.id, Err(err.clone())))
                        .collect();
                    let _ = tx.send(WorkerAsyncResult::RemoteDelegationReconciled {
                        host_id: trimmed_host,
                        entries,
                    });
                    return;
                }
            };
            let mut entries = Vec::with_capacity(in_flight.len());
            for rec in in_flight {
                let res = client
                    .delegate_reconcile(&RemoteDelegateReconcileParams {
                        request_id: rec.request_id,
                        payload_hash: rec.payload_hash,
                    })
                    .await;
                entries.push((rec.id, res));
            }
            let _ = tx.send(WorkerAsyncResult::RemoteDelegationReconciled {
                host_id: trimmed_host,
                entries,
            });
        });
    }

    pub(super) fn finish_remote_delegation_reconcile(
        &mut self,
        host_id: &str,
        entries: Vec<(String, Result<RemoteDelegateReconcileResponse, PeerRpcError>)>,
        now: i64,
    ) {
        let mut updated = Vec::new();
        for (local_del_id, res) in entries {
            match res {
                Ok(reconcile) => {
                    let confirmed_remote = reconcile
                        .delegation
                        .as_ref()
                        .filter(|d| {
                            matches!(
                                d.phase,
                                DelegationPhase::Accepted
                                    | DelegationPhase::Succeeded
                                    | DelegationPhase::Failed
                                    | DelegationPhase::Cancelled
                            )
                        });
                    if reconcile.found
                        && let Some(remote_del) = confirmed_remote
                        && let Some(remote_child_tid) = reconcile
                            .child_thread_id
                            .clone()
                            .or_else(|| remote_del.child_thread_id.clone())
                    {
                        let evidence = NativeAcceptanceEvidence::RemotePeer {
                            target_host_id: host_id.to_string(),
                            remote_delegation_id: remote_del.id.clone(),
                            remote_child_thread_id: remote_child_tid.clone(),
                        };
                        if let Ok(mut rec) = mark_accepted(
                            &mut self.db,
                            &local_del_id,
                            Some(&remote_child_tid),
                            &evidence,
                            now,
                        ) {
                            if remote_del.phase.is_terminal()
                                && let Ok(term) = mark_terminal(
                                    &mut self.db,
                                    &local_del_id,
                                    remote_del.phase,
                                    remote_del.result_cursor_seq,
                                    remote_del.error_message.as_deref(),
                                    now,
                                )
                            {
                                rec = term;
                                if let Some(outcome) =
                                    WatchTerminalOutcome::from_delegation_phase(remote_del.phase)
                                    && let Ok(settled) = settle_armed_watches_for_remote_target(
                                        &mut self.db,
                                        host_id,
                                        &remote_child_tid,
                                        outcome,
                                        remote_del.result_cursor_seq,
                                        remote_del.error_message.as_deref(),
                                        now,
                                    )
                                {
                                    for w in settled {
                                        self.drain_pending_watches_for_parent(
                                            &w.notify_thread_id,
                                            now,
                                        );
                                    }
                                }
                            }
                            updated.push(rec);
                        }
                    } else {
                        // Remote has no record or remains unconfirmed -> mark UnknownDispatch, NEVER re-run.
                        if let Ok(rec) = mark_unknown_dispatch(
                            &mut self.db,
                            &local_del_id,
                            "断网重连核对：目标主机无受理证据或仍处未确认态，已标为 UnknownDispatch（未自动重跑）",
                            now,
                        ) {
                            updated.push(rec);
                        }
                    }
                }
                Err(err) if err.status_code == 409 => {
                    self.emit(CoreEvent::Error {
                        operation: format!("ReconcileRemoteDelegations({host_id})"),
                        message: err.to_string(),
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("ReconcileRemoteDelegations({host_id})"),
                        message: err.to_string(),
                    });
                }
            }
        }
        self.emit(CoreEvent::RemoteDelegationsReconciled {
            host_id: host_id.to_string(),
            updated,
        });
    }
}
