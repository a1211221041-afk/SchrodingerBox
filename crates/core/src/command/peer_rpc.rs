//! Symmetric Peer RPC server/client routing, transport selection, and cross-host watch callbacks.

use std::collections::BTreeSet;

use super::*;
use crate::model::InteractionPayload;
use crate::peer::{
    METHOD_RESOLVE_INTERACTION, PeerCapabilityKind, PeerContext, PeerPermissionGrant,
    RemoteInteractionAction, RemotePendingInteraction, RemoteResolveInteractionParams,
    RemoteResolveInteractionResponse, constant_time_eq_ascii,
};

impl CoreWorker {
    // -------------------------------------------------------------------------
    // M6-04 / M6-05: Symmetric Peer RPC server/client routing, cross-host watch
    // callbacks, disconnect reconciliation, and on-demand remote view streaming
    // -------------------------------------------------------------------------

    pub(super) fn start_peer_server(
        &mut self,
        addr: SocketAddr,
        allow_loopback_for_test: bool,
    ) -> Result<SocketAddr, PeerError> {
        let acceptor = PeerMtlsAcceptor::new(
            &self.host_identity,
            Arc::new(self.peer_trust_store.clone()),
        )?;
        let backend = Arc::new(PeerRpcBackend::new(
            self.host_identity.host_id().to_string(),
            self.peer_control_client.clone(),
            self.subscriptions.clone(),
        ));
        let (bound_addr, metrics) =
            self.peer_net
                .start_server(addr, allow_loopback_for_test, acceptor, backend)?;
        self.peer_shared
            .set_server_state(Some(bound_addr), Some(metrics));
        Ok(bound_addr)
    }

    pub(super) fn stop_peer_server(&mut self) {
        self.peer_net.stop_server();
        self.peer_shared.set_server_state(None, None);
    }

    pub(super) fn stop_relay_registration(&mut self) {
        self.peer_net.stop_relay_registration();
        self.peer_shared.set_relay_state(RelayRegistrationState::Disabled);
    }

    pub(super) fn start_or_update_relay_registration(&mut self) -> Result<(), PeerError> {
        let Some(relay_url) = self
            .peer_relay_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            self.stop_relay_registration();
            self.emit(CoreEvent::PeerRelayStatusUpdated {
                relay_url: None,
                connected: false,
                message: "未启用".into(),
            });
            return Ok(());
        };

        let acceptor = PeerMtlsAcceptor::new(
            &self.host_identity,
            Arc::new(self.peer_trust_store.clone()),
        )?;
        let backend = Arc::new(PeerRpcBackend::new(
            self.host_identity.host_id().to_string(),
            self.peer_control_client.clone(),
            self.subscriptions.clone(),
        ));
        if self.peer_shared.server_metrics().is_none() {
            self.peer_shared
                .set_server_state(self.peer_shared.server_addr(), Some(Arc::clone(backend.metrics())));
        }
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        self.peer_net.start_relay_registration(
            relay_url,
            self.peer_relay_tls.clone(),
            self.host_identity.clone(),
            acceptor,
            backend,
            move |state| {
                peer_shared.set_relay_state(state.clone());
                let _ = tx.send(WorkerAsyncResult::PeerRelayStateChanged(state));
            },
        )?;
        Ok(())
    }

    pub(super) fn peer_mtls_connector(&self) -> PeerMtlsConnector {
        PeerMtlsConnector::new(
            self.host_identity.clone(),
            Arc::new(self.peer_trust_store.clone()),
        )
    }

    pub(super) fn peer_dial_target_for_host(&self, host_id: &str) -> Result<PeerDialTarget, PeerRpcError> {
        let trimmed = host_id.trim();
        let peer = self
            .db
            .get_paired_peer(trimmed)
            .map_err(|err| PeerRpcError::new(500, "store_error", err.to_string()))?
            .ok_or_else(|| {
                PeerRpcError::transport(format!(
                    "remote host '{trimmed}' is not paired or is offline"
                ))
            })?;
        if peer.revoked {
            return Err(PeerRpcError::new(
                403,
                "peer_revoked",
                format!("remote host '{trimmed}' has been revoked"),
            ));
        }
        let relay_url = peer
            .relay_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| self.peer_relay_url.clone());
        let has_direct = !self.peer_disable_direct_for_test && !peer.endpoints.is_empty();
        if !has_direct && relay_url.is_none() {
            return Err(PeerRpcError::transport(format!(
                "remote host '{trimmed}' has no reachable endpoints or configured relay_url"
            )));
        }
        Ok(PeerDialTarget {
            host_id: peer.host_id,
            endpoints: peer.endpoints,
            relay_url,
            relay_tls: self.peer_relay_tls.clone(),
            disable_direct: self.peer_disable_direct_for_test,
        })
    }

    /// Uniform default-deny authorization guard for all inbound Peer RPC calls (`WO-119A-1`).
    ///
    /// Verifies:
    /// 1. `ctx.caller_host_id` is an active (unrevoked) paired peer whose pinned certificate
    ///    fingerprint matches `ctx.caller_fp` (from mTLS `stream.peer()`).
    /// 2. A persisted `peer_grants` record exists and is active (unrevoked, unexpired, bound to
    ///    `ctx.caller_fp`). Peers without an active grant are ALWAYS denied (strict default-deny).
    /// 3. Every capability in `required_caps` is enabled on the grant.
    fn authorize_peer_request(
        &self,
        ctx: &PeerContext,
        required_caps: &[PeerCapabilityKind],
        now: i64,
    ) -> Result<PeerPermissionGrant, Box<PeerRpcControlReply>> {
        let norm_fp = normalize_sha256_hex(&ctx.caller_fp).map_err(|_| {
            Box::new(PeerRpcControlReply::err(
                403,
                "permission_denied",
                "invalid caller certificate fingerprint",
            ))
        })?;
        let peer = match self.db.get_paired_peer(&ctx.caller_host_id) {
            Ok(Some(p)) => p,
            Ok(None) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    403,
                    "permission_denied",
                    "caller peer is not paired",
                )));
            }
            Err(err) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    500,
                    "store_error",
                    err.to_string(),
                )));
            }
        };
        if peer.revoked || !constant_time_eq_ascii(&peer.cert_sha256, &norm_fp) {
            return Err(Box::new(PeerRpcControlReply::err(
                403,
                "permission_denied",
                "caller peer trust is revoked or fingerprint-mismatched",
            )));
        }

        let grant = match self.db.get_peer_grant(&ctx.caller_host_id) {
            Ok(Some(g)) => g,
            Ok(None) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    403,
                    "permission_denied",
                    "caller peer has no active permission grant",
                )));
            }
            Err(err) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    500,
                    "store_error",
                    err.to_string(),
                )));
            }
        };
        if !grant.is_active(now, &norm_fp) {
            return Err(Box::new(PeerRpcControlReply::err(
                403,
                "permission_denied",
                "caller peer permission grant is inactive, expired, revoked, or fingerprint-mismatched",
            )));
        }
        for cap in required_caps {
            if !grant.has_capability(*cap) {
                return Err(Box::new(PeerRpcControlReply::err(
                    403,
                    "permission_denied",
                    format!("caller peer grant lacks required capability '{}'", cap.code()),
                )));
            }
        }
        Ok(grant)
    }

    fn authorize_peer_workspace(
        &self,
        grant: &PeerPermissionGrant,
        shared_workspace_id: &str,
    ) -> Result<crate::peer::AuthorizedSharedWorkspace, Box<PeerRpcControlReply>> {
        let valid = validate_opaque_remote_id("shared_workspace_id", shared_workspace_id)
            .map_err(|rej| {
                Box::new(PeerRpcControlReply::err(rej.status_code, rej.code, rej.reason))
            })?;
        if !grant.allows_workspace(&valid) {
            return Err(Box::new(PeerRpcControlReply::err(
                404,
                "not_found",
                "resource not found",
            )));
        }
        match self.db.resolve_authorized_shared_workspace(&valid) {
            Ok(Some(ws)) => Ok(ws),
            Ok(None) => Err(Box::new(PeerRpcControlReply::err(
                404,
                "not_found",
                "resource not found",
            ))),
            Err(err) => Err(Box::new(PeerRpcControlReply::err(
                500,
                "store_error",
                err.to_string(),
            ))),
        }
    }

    fn authorize_peer_thread(
        &self,
        grant: &PeerPermissionGrant,
        thread_id: &str,
        expected_shared_workspace_id: Option<&str>,
        now: i64,
    ) -> Result<(ThreadSummary, crate::peer::AuthorizedSharedWorkspace), Box<PeerRpcControlReply>> {
        let tid = validate_opaque_remote_id("thread_id", thread_id).map_err(|rej| {
            Box::new(PeerRpcControlReply::err(rej.status_code, rej.code, rej.reason))
        })?;
        let valid_expected = if let Some(expected) = expected_shared_workspace_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(
                validate_opaque_remote_id("shared_workspace_id", expected).map_err(|rej| {
                    Box::new(PeerRpcControlReply::err(rej.status_code, rej.code, rej.reason))
                })?,
            )
        } else {
            None
        };
        let meta = match self.db.get_thread_metadata(&tid, now) {
            Ok(Some(m)) => m,
            Ok(None) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    404,
                    "not_found",
                    "resource not found",
                )));
            }
            Err(err) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    500,
                    "store_error",
                    err.to_string(),
                )));
            }
        };
        match self.db.get_thread_archived_at_ms(&tid) {
            Ok(Some(_)) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    404,
                    "not_found",
                    "resource not found",
                )));
            }
            Ok(None) => {}
            Err(err) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    500,
                    "store_error",
                    err.to_string(),
                )));
            }
        }
        let auth_ws = match self
            .db
            .resolve_authorized_shared_workspace_for_project(&meta.workspace_id)
        {
            Ok(Some(ws)) => ws,
            Ok(None) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    404,
                    "not_found",
                    "resource not found",
                )));
            }
            Err(err) => {
                return Err(Box::new(PeerRpcControlReply::err(
                    500,
                    "store_error",
                    err.to_string(),
                )));
            }
        };
        if let Some(ref expected) = valid_expected
            && &auth_ws.shared_workspace_id != expected
        {
            return Err(Box::new(PeerRpcControlReply::err(
                404,
                "not_found",
                "resource not found",
            )));
        }
        if !grant.allows_workspace(&auth_ws.shared_workspace_id)
            || !grant.allows_harness_and_model(meta.harness, meta.model_id.as_deref())
        {
            return Err(Box::new(PeerRpcControlReply::err(
                404,
                "not_found",
                "resource not found",
            )));
        }
        Ok((meta, auth_ws))
    }

    fn delegation_visible_to_grant(
        &self,
        grant: &PeerPermissionGrant,
        rec: &DelegationRecord,
    ) -> bool {
        if !grant.allowed_harnesses.contains(&rec.harness) {
            return false;
        }
        let Ok(Some(ws)) = self
            .db
            .resolve_authorized_shared_workspace_for_project(&rec.workspace_id)
        else {
            return false;
        };
        grant.allows_workspace(&ws.shared_workspace_id)
    }

    pub(super) fn handle_peer_rpc_call(
        &mut self,
        ctx: &PeerContext,
        method: &str,
        params: serde_json::Value,
        now: i64,
    ) -> PeerRpcControlReply {
        if let Err(rej) = audit_remote_json_value(&params) {
            return PeerRpcControlReply::err(rej.status_code, rej.code, rej.reason);
        }
        let caller_host_id = ctx.caller_host_id.as_str();
        let _conn_id = ctx.conn_id;
        let local_host_id = self.host_identity.host_id().to_string();
        let caller_principal = format!("peer:{caller_host_id}");

        match method {
            METHOD_LIST_SHARED_WORKSPACES => {
                let grant = match self.authorize_peer_request(ctx, &[], now) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                match self.db.list_authorized_shared_workspaces() {
                    Ok(rows) => {
                        let workspaces: Vec<RemoteSharedWorkspaceInfo> = rows
                            .into_iter()
                            .filter(|ws| grant.allows_workspace(&ws.shared_workspace_id))
                            .map(|ws| RemoteSharedWorkspaceInfo {
                                shared_workspace_id: ws.shared_workspace_id,
                                name: ws.project_name,
                            })
                            .collect();
                        PeerRpcControlReply::ok(
                            serde_json::to_value(ListSharedWorkspacesResponse {
                                host_id: local_host_id,
                                workspaces,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    Err(err) => PeerRpcControlReply::err(500, "store_error", err.to_string()),
                }
            }
            METHOD_GET_CAPABILITIES => {
                let grant = match self.authorize_peer_request(ctx, &[], now) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteGetCapabilitiesParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let resolved_sw_id = if let Some(ref sw_id) = req.shared_workspace_id {
                    match self.authorize_peer_workspace(&grant, sw_id) {
                        Ok(ws) => Some(ws.shared_workspace_id),
                        Err(reply) => return *reply,
                    }
                } else {
                    None
                };
                let mut harnesses = Vec::new();
                let mut models_by_harness = BTreeMap::new();
                for harness in &grant.allowed_harnesses {
                    if let Some(models) = grant.allowed_models.get(harness) {
                        let cleaned: Vec<String> = models
                            .iter()
                            .map(|m| m.trim().to_string())
                            .filter(|m| !m.is_empty())
                            .collect();
                        if !cleaned.is_empty() {
                            harnesses.push(*harness);
                            models_by_harness.insert(*harness, cleaned);
                        }
                    }
                }
                PeerRpcControlReply::ok(
                    serde_json::to_value(RemoteCapabilitiesResponse {
                        host_id: local_host_id,
                        shared_workspace_id: resolved_sw_id,
                        harnesses,
                        models_by_harness,
                        capabilities: grant.capabilities.clone(),
                    })
                    .unwrap_or_else(|_| serde_json::json!({})),
                )
            }
            METHOD_CREATE_THREAD => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::CreateThread, PeerCapabilityKind::Send],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteCreateThreadParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                if let Some(ref op_id) = req.client_op_id
                    && let Err(rej) = validate_opaque_remote_id("client_op_id", op_id)
                {
                    return PeerRpcControlReply::err(rej.status_code, rej.code, rej.reason);
                }
                if req.first_prompt.trim().is_empty() && req.annotations.is_empty() {
                    return PeerRpcControlReply::err(
                        400,
                        "invalid_payload",
                        "create_thread first_prompt must not be empty",
                    );
                }
                let workspace = match self.authorize_peer_workspace(&grant, &req.shared_workspace_id)
                {
                    Ok(ws) => ws,
                    Err(reply) => return *reply,
                };
                let requested_model = req
                    .model_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let effective_model_id: String = if let Some(m) = requested_model {
                    if !grant.allows_harness_and_model(req.harness, Some(m)) {
                        return PeerRpcControlReply::err(
                            403,
                            "permission_denied",
                            format!(
                                "harness '{}' with model '{}' is not permitted by peer grant",
                                req.harness.code(),
                                m
                            ),
                        );
                    }
                    m.to_string()
                } else if let Some(default_model) = grant.default_model_for_harness(req.harness) {
                    default_model.to_string()
                } else {
                    return PeerRpcControlReply::err(
                        403,
                        "permission_denied",
                        format!(
                            "harness '{}' is not permitted by peer grant",
                            req.harness.code()
                        ),
                    );
                };

                // Ordinary remote thread creation: never creates a delegation record or fake
                // parent lineage, and uses a non-User background origin so the callee desktop UI
                // does not hijack local focus away from the callee operator.
                let origin = SubmitOrigin::Delegation {
                    request_id: String::new(),
                    parent_thread_id: String::new(),
                };
                let harness_prompt =
                    crate::delegation::tools::format_prompt_with_references_and_annotations(
                        &req.first_prompt,
                        &[],
                        &req.annotations,
                    );
                let (created_thread, user_item, created_new_thread) = match self
                    .db
                    .submit_prompt_with_attachments(
                        &workspace.project_id,
                        None,
                        &req.first_prompt,
                        req.harness,
                        Some(effective_model_id.as_str()),
                        req.thinking_level,
                        &origin,
                        &[],
                        &req.annotations,
                        &[],
                        now,
                    ) {
                    Ok(triple) => triple,
                    Err(err) => {
                        return PeerRpcControlReply::err(500, "store_error", err.to_string());
                    }
                };

                let response_model = created_thread
                    .model_id
                    .clone()
                    .or_else(|| Some(effective_model_id.clone()));
                let response_thinking = created_thread.thinking_level;
                let user_item_seq = user_item.item_seq;
                let created_tid = created_thread.id.clone();

                self.emit(CoreEvent::PromptSubmitted {
                    thread: created_thread.clone(),
                    user_item,
                    created_new_thread,
                    origin,
                });
                self.enqueue_and_dispatch_prompt_with_images(
                    created_thread,
                    harness_prompt,
                    Vec::new(),
                    Some(effective_model_id),
                    response_thinking,
                    now,
                );

                PeerRpcControlReply::ok(
                    serde_json::to_value(RemoteCreateThreadResponse {
                        host_id: local_host_id,
                        thread_id: created_tid,
                        shared_workspace_id: workspace.shared_workspace_id,
                        harness: req.harness,
                        model_id: response_model,
                        thinking_level: response_thinking,
                        user_item_seq,
                    })
                    .unwrap_or_else(|_| serde_json::json!({})),
                )
            }
            METHOD_UPDATE_THREAD_CONFIG => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::ChangeConfig],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteUpdateThreadConfigParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let (meta, _ws) = match self.authorize_peer_thread(
                    &grant,
                    &req.thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                let target_model = if let Some(ref raw_model) = req.model_id {
                    let trimmed = raw_model.trim();
                    if trimmed.is_empty() {
                        return PeerRpcControlReply::err(
                            400,
                            "invalid_payload",
                            "update_thread_config model_id must not be empty",
                        );
                    }
                    if !grant.allows_harness_and_model(meta.harness, Some(trimmed)) {
                        return PeerRpcControlReply::err(
                            403,
                            "permission_denied",
                            format!(
                                "harness '{}' with model '{}' is not permitted by peer grant",
                                meta.harness.code(),
                                trimmed
                            ),
                        );
                    }
                    Some(trimmed.to_string())
                } else {
                    meta.model_id.clone()
                };
                let target_thinking = req.thinking_level.or(meta.thinking_level);
                match self.apply_thread_config_update(
                    &meta.id,
                    target_model.clone(),
                    target_thinking,
                    now,
                ) {
                    Ok(ev_opt) => {
                        if let Some(ev) = ev_opt {
                            self.emit(ev);
                        }
                        PeerRpcControlReply::ok(
                            serde_json::to_value(RemoteUpdateThreadConfigResponse {
                                host_id: local_host_id,
                                thread_id: meta.id,
                                model_id: target_model,
                                thinking_level: target_thinking,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    Err(err) => PeerRpcControlReply::err(400, "config_update_failed", err),
                }
            }
            METHOD_LIST_THREADS => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::ListThreads],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: ListRemoteThreadsParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                if let Some(ref sw_id) = req.shared_workspace_id
                    && let Err(reply) = self.authorize_peer_workspace(&grant, sw_id)
                {
                    return *reply;
                }
                let limit = req.limit.unwrap_or(20).clamp(1, 100);
                let hydrate_ancestors = req
                    .search
                    .as_deref()
                    .map(str::trim)
                    .is_none_or(str::is_empty);
                match self.db.list_granted_shared_workspace_threads(
                    &grant,
                    req.shared_workspace_id.as_deref(),
                    req.search.as_deref(),
                    req.cursor.as_deref(),
                    limit,
                    now,
                ) {
                    Ok(page) => {
                        const MAX_HYDRATED_ANCESTORS: usize = 64;
                        let mut pending_interactions = Vec::new();
                        let mut threads = Vec::with_capacity(page.threads.len());
                        let mut seen_ids = BTreeSet::new();
                        let mut pending_parent_ids = VecDeque::new();
                        for (sw_id, summary) in page.threads {
                            seen_ids.insert(summary.id.clone());
                            if hydrate_ancestors
                                && let Some(pid) = summary
                                    .parent_thread_id
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                            {
                                pending_parent_ids.push_back(pid.to_string());
                            }
                            for pending in &summary.pending_interactions {
                                pending_interactions.push(RemotePendingInteraction {
                                    host_id: local_host_id.clone(),
                                    shared_workspace_id: sw_id.clone(),
                                    thread_id: summary.id.clone(),
                                    thread_title: summary.title.clone(),
                                    harness: summary.harness,
                                    interaction_id: pending.id.clone(),
                                    kind: pending.kind,
                                    summary: pending.summary.clone(),
                                    updated_at_ms: summary.updated_at_ms,
                                });
                            }
                            threads.push(RemoteThreadSummary::from_local_summary(
                                &local_host_id,
                                &sw_id,
                                &summary,
                            ));
                        }
                        let mut hydrated_ancestors = 0usize;
                        while hydrated_ancestors < MAX_HYDRATED_ANCESTORS
                            && let Some(pid) = pending_parent_ids.pop_front()
                        {
                            if !seen_ids.insert(pid.clone()) {
                                continue;
                            }
                            let Ok((meta, auth_ws)) = self.authorize_peer_thread(
                                &grant,
                                &pid,
                                req.shared_workspace_id.as_deref(),
                                now,
                            ) else {
                                continue;
                            };
                            if let Some(grandparent_id) = meta
                                .parent_thread_id
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                pending_parent_ids.push_back(grandparent_id.to_string());
                            }
                            for pending in &meta.pending_interactions {
                                pending_interactions.push(RemotePendingInteraction {
                                    host_id: local_host_id.clone(),
                                    shared_workspace_id: auth_ws.shared_workspace_id.clone(),
                                    thread_id: meta.id.clone(),
                                    thread_title: meta.title.clone(),
                                    harness: meta.harness,
                                    interaction_id: pending.id.clone(),
                                    kind: pending.kind,
                                    summary: pending.summary.clone(),
                                    updated_at_ms: meta.updated_at_ms,
                                });
                            }
                            threads.push(RemoteThreadSummary::from_local_summary(
                                &local_host_id,
                                &auth_ws.shared_workspace_id,
                                &meta,
                            ));
                            hydrated_ancestors += 1;
                        }
                        PeerRpcControlReply::ok(
                            serde_json::to_value(ListRemoteThreadsResponse {
                                host_id: local_host_id,
                                threads,
                                next_cursor: page.next_cursor,
                                has_more: page.has_more,
                                pending_interactions,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    Err(err) => PeerRpcControlReply::err(400, "invalid_payload", err.to_string()),
                }
            }
            METHOD_READ_THREAD => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::ReadThread],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: ReadRemoteThreadParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let (meta, _ws) = match self.authorize_peer_thread(
                    &grant,
                    &req.thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                let view = req.view.trim().to_ascii_lowercase();
                let canonical_uri = format!("thread://{local_host_id}/{}", meta.id);
                if view != "result" && view != "messages" {
                    return PeerRpcControlReply::err(
                        400,
                        "invalid_payload",
                        format!("unsupported thread_read view '{}'", req.view),
                    );
                }
                if let (Some(a), Some(c)) = (req.at_seq, req.cursor_seq)
                    && a != c
                {
                    return PeerRpcControlReply::err(
                        400,
                        "invalid_payload",
                        format!("conflicting at_seq ({a}) and cursor_seq ({c})"),
                    );
                }
                let pinned_seq = req.at_seq.or(req.cursor_seq);
                let expected_sha256 = match req.expected_sha256.as_deref() {
                    None => None,
                    Some(raw) => match normalize_sha256_hex(raw) {
                        Ok(norm) => Some(norm),
                        Err(_) => {
                            return PeerRpcControlReply::err(
                                400,
                                "invalid_payload",
                                format!(
                                    "invalid expected_sha256 '{}' (expected 64-character hex SHA-256 digest)",
                                    raw.trim()
                                ),
                            );
                        }
                    },
                };

                if let Some(target_seq) = pinned_seq {
                    if req.before_seq.is_some() || req.after_seq.is_some() {
                        return PeerRpcControlReply::err(
                            400,
                            "invalid_payload",
                            "at_seq/cursor_seq cannot be combined with before_seq or after_seq",
                        );
                    }
                    let (default_budget, hard_cap) = if view == "messages" {
                        (
                            DEFAULT_THREAD_READ_MESSAGES_MAX_BYTES,
                            MAX_THREAD_READ_MESSAGES_MAX_BYTES,
                        )
                    } else {
                        (
                            DEFAULT_THREAD_READ_RESULT_MAX_BYTES,
                            MAX_THREAD_READ_RESULT_MAX_BYTES,
                        )
                    };
                    let max_bytes = req.max_bytes.unwrap_or(default_budget).clamp(1, hard_cap);
                    let pinned_view =
                        match self.db.read_thread_item_at_seq(&meta.id, target_seq, max_bytes) {
                            Ok(v) => v,
                            Err(StoreError::InvalidInput(msg)) => {
                                return PeerRpcControlReply::err(409, "item_not_readable", msg);
                            }
                            Err(err) => {
                                return PeerRpcControlReply::err(
                                    500,
                                    "store_error",
                                    err.to_string(),
                                );
                            }
                        };
                    let Some(item) = pinned_view.item else {
                        return PeerRpcControlReply::err(
                            404,
                            "not_found",
                            format!("item_seq {target_seq} not found in thread '{}'", meta.id),
                        );
                    };
                    if let Some(ref expected) = expected_sha256
                        && expected != &item.content_sha256
                    {
                        return PeerRpcControlReply::err(
                            409,
                            "content_drift_detected",
                            format!(
                                "content drift detected at item_seq {}: expected sha256 {}, actual {}",
                                item.item_seq, expected, item.content_sha256
                            ),
                        );
                    }
                    let checksum_verified = expected_sha256.is_some();
                    if view == "messages" {
                        let item_seq = item.item_seq;
                        let content_sha256 = item.content_sha256.clone();
                        let total_bytes = item.byte_len;
                        let truncated = item.truncated;
                        return PeerRpcControlReply::ok(serde_json::json!({
                            "ok": true,
                            "view": "messages",
                            "host_id": local_host_id,
                            "thread_id": meta.id,
                            "uri": canonical_uri,
                            "title": meta.title,
                            "harness": meta.harness.code(),
                            "pinned_seq": target_seq,
                            "item_seq": item_seq,
                            "content_sha256": content_sha256,
                            "checksum_verified": checksum_verified,
                            "drifted": false,
                            "earliest_seq": Some(item_seq),
                            "latest_seq": pinned_view.latest_seq,
                            "next_before_seq": serde_json::Value::Null,
                            "next_after_seq": Some(item_seq),
                            "has_more": false,
                            "total_bytes": total_bytes,
                            "max_bytes": pinned_view.max_bytes,
                            "truncated": truncated,
                            "messages": [item],
                        }));
                    }
                    return PeerRpcControlReply::ok(serde_json::json!({
                        "ok": true,
                        "view": "result",
                        "host_id": local_host_id,
                        "thread_id": meta.id,
                        "uri": canonical_uri,
                        "title": meta.title,
                        "harness": meta.harness.code(),
                        "pinned_seq": target_seq,
                        "item_seq": item.item_seq,
                        "content_sha256": item.content_sha256,
                        "checksum_verified": checksum_verified,
                        "drifted": false,
                        "latest_seq": pinned_view.latest_seq,
                        "max_bytes": pinned_view.max_bytes,
                        "result": item,
                    }));
                }

                if view == "result" {
                    let max_bytes = req
                        .max_bytes
                        .unwrap_or(DEFAULT_THREAD_READ_RESULT_MAX_BYTES)
                        .clamp(1, MAX_THREAD_READ_RESULT_MAX_BYTES);
                    match self.db.read_thread_result(&meta.id, max_bytes) {
                        Ok(rv) => {
                            if let Some(ref expected) = expected_sha256 {
                                match rv.result.as_ref() {
                                    None => {
                                        return PeerRpcControlReply::err(
                                            409,
                                            "content_drift_detected",
                                            format!(
                                                "no finalized assistant result in thread '{}' to match expected sha256 {expected}",
                                                meta.id
                                            ),
                                        );
                                    }
                                    Some(res) if &res.content_sha256 != expected => {
                                        return PeerRpcControlReply::err(
                                            409,
                                            "content_drift_detected",
                                            format!(
                                                "content drift detected at item_seq {}: expected sha256 {}, actual {}",
                                                res.item_seq, expected, res.content_sha256
                                            ),
                                        );
                                    }
                                    Some(_) => {}
                                }
                            }
                            let item_seq = rv.result.as_ref().map(|r| r.item_seq);
                            let content_sha256 =
                                rv.result.as_ref().map(|r| r.content_sha256.clone());
                            PeerRpcControlReply::ok(serde_json::json!({
                                "ok": true,
                                "view": "result",
                                "host_id": local_host_id,
                                "thread_id": meta.id,
                                "uri": canonical_uri,
                                "title": meta.title,
                                "harness": meta.harness.code(),
                                "item_seq": item_seq,
                                "content_sha256": content_sha256,
                                "checksum_verified": expected_sha256.is_some(),
                                "drifted": false,
                                "latest_seq": rv.latest_seq,
                                "max_bytes": rv.max_bytes,
                                "result": rv.result,
                            }))
                        }
                        Err(err) => PeerRpcControlReply::err(500, "store_error", err.to_string()),
                    }
                } else {
                    if expected_sha256.is_some() {
                        return PeerRpcControlReply::err(
                            400,
                            "invalid_payload",
                            "expected_sha256 in 'messages' view requires at_seq or cursor_seq",
                        );
                    }
                    if req.before_seq.is_some() && req.after_seq.is_some() {
                        return PeerRpcControlReply::err(
                            400,
                            "invalid_payload",
                            "before_seq and after_seq cannot be specified together",
                        );
                    }
                    let limit = req.limit.unwrap_or(20).clamp(1, 100);
                    let max_bytes = req
                        .max_bytes
                        .unwrap_or(DEFAULT_THREAD_READ_MESSAGES_MAX_BYTES)
                        .clamp(1, MAX_THREAD_READ_MESSAGES_MAX_BYTES);
                    match self.db.read_thread_messages(
                        &meta.id,
                        req.before_seq,
                        req.after_seq,
                        limit,
                        max_bytes,
                    ) {
                        Ok(page) => PeerRpcControlReply::ok(serde_json::json!({
                            "ok": true,
                            "view": "messages",
                            "host_id": local_host_id,
                            "thread_id": meta.id,
                            "uri": canonical_uri,
                            "title": meta.title,
                            "harness": meta.harness.code(),
                            "earliest_seq": page.earliest_seq,
                            "latest_seq": page.latest_seq,
                            "next_before_seq": page.next_before_seq,
                            "next_after_seq": page.next_after_seq,
                            "has_more": page.has_more,
                            "total_bytes": page.total_bytes,
                            "max_bytes": page.max_bytes,
                            "truncated": page.truncated,
                            "messages": page.messages,
                        })),
                        Err(err) => PeerRpcControlReply::err(500, "store_error", err.to_string()),
                    }
                }
            }
            METHOD_DELEGATE_START => {
                let req: RemoteDelegateStartParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let mut required_caps = vec![
                    PeerCapabilityKind::Delegate,
                    PeerCapabilityKind::CreateThread,
                    PeerCapabilityKind::Send,
                ];
                if req.watch {
                    required_caps.push(PeerCapabilityKind::Watch);
                }
                let grant = match self.authorize_peer_request(ctx, &required_caps, now) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let request_id = match validate_opaque_remote_id("request_id", &req.request_id) {
                    Ok(v) => v,
                    Err(rej) => {
                        return PeerRpcControlReply::err(rej.status_code, rej.code, rej.reason);
                    }
                };
                let workspace = match self.authorize_peer_workspace(&grant, &req.shared_workspace_id)
                {
                    Ok(ws) => ws,
                    Err(reply) => return *reply,
                };
                let shared_ws_id = workspace.shared_workspace_id.clone();
                let parent_tid = match req.parent_thread_id {
                    Some(ref p) => match validate_opaque_remote_id("parent_thread_id", p) {
                        Ok(v) => Some(v),
                        Err(rej) => {
                            return PeerRpcControlReply::err(
                                rej.status_code,
                                rej.code,
                                rej.reason,
                            );
                        }
                    },
                    None => None,
                };
                if req.prompt.trim().is_empty() {
                    return PeerRpcControlReply::err(
                        400,
                        "invalid_payload",
                        "delegate_start prompt must not be empty",
                    );
                }
                let worktree_spec = match validate_worktree_spec_parts(
                    req.worktree_branch.as_deref(),
                    req.worktree_base_ref.as_deref(),
                ) {
                    Ok(spec) => spec,
                    Err(err) => {
                        return PeerRpcControlReply::err(
                            err.status_code(),
                            err.error_code(),
                            err.to_string(),
                        );
                    }
                };
                let requested_model = req
                    .model_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let effective_model_id: String = if let Some(m) = requested_model {
                    if !grant.allows_harness_and_model(req.harness, Some(m)) {
                        return PeerRpcControlReply::err(
                            403,
                            "permission_denied",
                            format!(
                                "harness '{}' with model '{}' is not permitted by peer grant",
                                req.harness.code(),
                                m
                            ),
                        );
                    }
                    m.to_string()
                } else if let Some(default_model) = grant.default_model_for_harness(req.harness) {
                    default_model.to_string()
                } else {
                    return PeerRpcControlReply::err(
                        403,
                        "permission_denied",
                        format!(
                            "harness '{}' is not permitted by peer grant",
                            req.harness.code()
                        ),
                    );
                };
                if worktree_spec.is_some()
                    && let Err(err) = ensure_worktree_allowed(&self.db, &workspace.project_id)
                {
                    return PeerRpcControlReply::err(
                        err.status_code(),
                        err.error_code(),
                        err.to_string(),
                    );
                }

                let worktree_branch = worktree_spec.as_ref().map(|s| s.branch.clone());
                let worktree_base_ref = worktree_spec.as_ref().and_then(|s| s.base_ref.clone());
                let computed_hash = canonical_remote_delegate_payload_hash_with_worktree(
                    &shared_ws_id,
                    req.harness,
                    &req.prompt,
                    req.model_id.as_deref(),
                    req.thinking_level,
                    worktree_branch.as_deref(),
                    worktree_base_ref.as_deref(),
                );
                let payload_hash = req
                    .payload_hash
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or(computed_hash);

                let reg_req = RegisterDelegationRequest {
                    caller_principal: caller_principal.clone(),
                    request_id,
                    payload_hash,
                    parent_thread_id: None,
                    target_host_id: None,
                    workspace_id: workspace.project_id.clone(),
                    harness: req.harness,
                    worktree_branch: worktree_branch.clone(),
                    worktree_base_ref: worktree_base_ref.clone(),
                };
                let outcome = match register_delegation(&mut self.db, &reg_req, now) {
                    Ok(o) => o,
                    Err(err) => {
                        let code = if err.status_code() == 409 {
                            "idempotency_conflict"
                        } else {
                            "delegation_error"
                        };
                        return PeerRpcControlReply::err(err.status_code(), code, err.to_string());
                    }
                };

                match outcome {
                    RegisterDelegationOutcome::Deduplicated(existing) => {
                        let child_tid = existing.child_thread_id.clone();
                        PeerRpcControlReply::ok(
                            serde_json::to_value(RemoteDelegateStartResponse {
                                host_id: local_host_id,
                                deduplicated: true,
                                delegation: existing,
                                child_thread_id: child_tid,
                                watch_id: None,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    RegisterDelegationOutcome::Created(created) => {
                        let provisioned_worktree = if let Some(ref spec) = worktree_spec {
                            match provision_managed_worktree(
                                std::path::Path::new(&workspace.local_path),
                                spec,
                            ) {
                                Ok(wt) => Some(wt),
                                Err(err) => {
                                    let _ = mark_terminal(
                                        &mut self.db,
                                        &created.id,
                                        DelegationPhase::Failed,
                                        None,
                                        Some(&err.to_string()),
                                        now,
                                    );
                                    return PeerRpcControlReply::err(
                                        err.status_code(),
                                        err.error_code(),
                                        err.to_string(),
                                    );
                                }
                            }
                        } else {
                            None
                        };

                        let effective_prompt =
                            format_prompt_with_thread_references(&req.prompt, &req.references);
                        let origin = SubmitOrigin::Delegation {
                            request_id: created.id.clone(),
                            // Remote parent thread lives on the caller host, not in local SQLite `threads`.
                            parent_thread_id: String::new(),
                        };
                        let (mut child_thread, user_item, created_new_thread) = match self
                            .db
                            .submit_prompt_with_references(
                                &workspace.project_id,
                                None,
                                &req.prompt,
                                req.harness,
                                Some(effective_model_id.as_str()),
                                req.thinking_level,
                                &origin,
                                &req.references,
                                now,
                            ) {
                            Ok(triple) => triple,
                            Err(err) => {
                                let _ = mark_terminal(
                                    &mut self.db,
                                    &created.id,
                                    DelegationPhase::Failed,
                                    None,
                                    Some(&err.to_string()),
                                    now,
                                );
                                return PeerRpcControlReply::err(
                                    500,
                                    "dispatch_failed",
                                    err.to_string(),
                                );
                            }
                        };

                        if let Some(ref wt) = provisioned_worktree {
                            let _ = self.db.set_thread_worktree(
                                &child_thread.id,
                                &wt.path,
                                &wt.branch,
                                wt.base_ref.as_deref(),
                                now,
                            );
                            let _ = set_delegation_worktree_path(
                                &mut self.db,
                                &created.id,
                                &wt.path,
                                now,
                            );
                        }

                        if let Ok(dispatched) = mark_dispatching(
                            &mut self.db,
                            &created.id,
                            Some(&child_thread.id),
                            now,
                        ) {
                            child_thread.delegation_request_id = Some(dispatched.id.clone());
                            child_thread.delegation_phase = Some(dispatched.phase);
                            self.active_delegations_by_child
                                .insert(child_thread.id.clone(), created.id.clone());
                        }
                        self.emit(CoreEvent::PromptSubmitted {
                            thread: child_thread.clone(),
                            user_item,
                            created_new_thread,
                            origin,
                        });
                        if let Some(ref wt) = provisioned_worktree {
                            self.emit(CoreEvent::ThreadWorktreeUpdated {
                                thread_id: child_thread.id.clone(),
                                worktree: wt.to_thread_info(),
                            });
                        }

                        let watch_id = if req.watch {
                            let timeout_ms = normalize_watch_timeout_ms(req.watch_timeout_ms)
                                .ok()
                                .flatten()
                                .unwrap_or(crate::watch::DEFAULT_WATCH_TIMEOUT_MS);
                            let wid = self.next_notice_id("rwatch");
                            let sub = RemoteWatchSubscriber {
                                caller_host_id: caller_host_id.to_string(),
                                target_thread_id: child_thread.id.clone(),
                                notify_thread_id: parent_tid.unwrap_or_default(),
                                delegation_request_id: Some(created.id.clone()),
                                expires_at_ms: now.saturating_add(timeout_ms),
                            };
                            self.remote_watch_subscribers
                                .entry(child_thread.id.clone())
                                .or_default()
                                .push(sub);
                            Some(wid)
                        } else {
                            None
                        };

                        self.enqueue_and_dispatch_prompt(
                            child_thread.clone(),
                            effective_prompt,
                            Some(effective_model_id),
                            req.thinking_level,
                            now,
                        );

                        let latest_rec = get_delegation(&self.db, &created.id)
                            .ok()
                            .flatten()
                            .unwrap_or(created);
                        PeerRpcControlReply::ok(
                            serde_json::to_value(RemoteDelegateStartResponse {
                                host_id: local_host_id,
                                deduplicated: false,
                                delegation: latest_rec,
                                child_thread_id: Some(child_thread.id),
                                watch_id,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                }
            }
            METHOD_DELEGATE_RECONCILE => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::Delegate],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteDelegateReconcileParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let request_id = match validate_opaque_remote_id("request_id", &req.request_id) {
                    Ok(v) => v,
                    Err(rej) => {
                        return PeerRpcControlReply::err(rej.status_code, rej.code, rej.reason);
                    }
                };
                match get_delegation_by_key(&self.db, &caller_principal, &request_id) {
                    Ok(Some(existing)) if self.delegation_visible_to_grant(&grant, &existing) => {
                        if existing.payload_hash != req.payload_hash.trim() {
                            return PeerRpcControlReply::err(
                                409,
                                "idempotency_conflict",
                                format!(
                                    "409 Conflict: ({caller_principal}, {request_id}) exists with a different payload_hash"
                                ),
                            );
                        }
                        let child_tid = existing.child_thread_id.clone();
                        PeerRpcControlReply::ok(
                            serde_json::to_value(RemoteDelegateReconcileResponse {
                                host_id: local_host_id,
                                found: true,
                                delegation: Some(existing),
                                child_thread_id: child_tid,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    Ok(Some(_)) | Ok(None) => PeerRpcControlReply::ok(
                        serde_json::to_value(RemoteDelegateReconcileResponse {
                            host_id: local_host_id,
                            found: false,
                            delegation: None,
                            child_thread_id: None,
                        })
                        .unwrap_or_else(|_| serde_json::json!({})),
                    ),
                    Err(err) => {
                        PeerRpcControlReply::err(err.status_code(), "store_error", err.to_string())
                    }
                }
            }
            METHOD_DELEGATE_STATUS => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::Delegate],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteDelegateStatusParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                if let Some(ref del_id) = req.delegation_id {
                    match get_delegation(&self.db, del_id) {
                        Ok(Some(rec))
                            if rec.caller_principal == caller_principal
                                && self.delegation_visible_to_grant(&grant, &rec) =>
                        {
                            PeerRpcControlReply::ok(serde_json::json!({
                                "ok": true,
                                "host_id": local_host_id,
                                "delegation": rec,
                            }))
                        }
                        Ok(Some(_)) | Ok(None) => PeerRpcControlReply::err(
                            404,
                            "not_found",
                            "resource not found",
                        ),
                        Err(err) => PeerRpcControlReply::err(
                            err.status_code(),
                            "store_error",
                            err.to_string(),
                        ),
                    }
                } else if let Some(ref req_id) = req.request_id {
                    match get_delegation_by_key(&self.db, &caller_principal, req_id) {
                        Ok(Some(rec)) if self.delegation_visible_to_grant(&grant, &rec) => {
                            PeerRpcControlReply::ok(serde_json::json!({
                                "ok": true,
                                "host_id": local_host_id,
                                "delegation": rec,
                            }))
                        }
                        Ok(Some(_)) | Ok(None) => PeerRpcControlReply::err(
                            404,
                            "not_found",
                            "resource not found",
                        ),
                        Err(err) => PeerRpcControlReply::err(
                            err.status_code(),
                            "store_error",
                            err.to_string(),
                        ),
                    }
                } else {
                    let limit = req.limit.unwrap_or(20).clamp(1, 100);
                    match list_delegations(
                        &self.db,
                        &DelegationListFilter {
                            parent_thread_id: None,
                            child_thread_id: None,
                            phase: None,
                            limit: Some(limit * 4),
                        },
                    ) {
                        Ok(all) => {
                            let mine: Vec<DelegationRecord> = all
                                .into_iter()
                                .filter(|r| {
                                    r.caller_principal == caller_principal
                                        && self.delegation_visible_to_grant(&grant, r)
                                })
                                .take(limit)
                                .collect();
                            PeerRpcControlReply::ok(serde_json::json!({
                                "ok": true,
                                "host_id": local_host_id,
                                "delegations": mine,
                            }))
                        }
                        Err(err) => PeerRpcControlReply::err(
                            err.status_code(),
                            "store_error",
                            err.to_string(),
                        ),
                    }
                }
            }
            METHOD_THREAD_SEND => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::Send],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteThreadSendParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                if req.message.trim().is_empty() && req.annotations.is_empty() {
                    return PeerRpcControlReply::err(
                        400,
                        "invalid_payload",
                        "thread_send message must not be empty",
                    );
                }
                let (meta, _ws) = match self.authorize_peer_thread(
                    &grant,
                    &req.thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                let origin = SubmitOrigin::Delegation {
                    request_id: meta
                        .delegation_request_id
                        .clone()
                        .unwrap_or_else(|| format!("peer-send-{caller_host_id}-{now}")),
                    parent_thread_id: caller_principal,
                };
                if req.annotations.is_empty() {
                    self.handle_command(UiCommand::SubmitPrompt {
                        workspace_id: meta.workspace_id.clone(),
                        thread_id: Some(meta.id.clone()),
                        content: req.message.clone(),
                        harness: meta.harness,
                        model_id: meta.model_id.clone(),
                        thinking_level: meta.thinking_level,
                        origin,
                        references: Vec::new(),
                    });
                } else {
                    self.handle_command(UiCommand::SubmitAnnotatedPrompt {
                        workspace_id: meta.workspace_id.clone(),
                        thread_id: Some(meta.id.clone()),
                        content: req.message.clone(),
                        harness: meta.harness,
                        model_id: meta.model_id.clone(),
                        thinking_level: meta.thinking_level,
                        origin,
                        references: Vec::new(),
                        annotations: req.annotations,
                    });
                }
                let latest_seq = self
                    .db
                    .load_transcript_tail(&meta.id, 1)
                    .ok()
                    .and_then(|p| p.latest_seq);
                PeerRpcControlReply::ok(serde_json::json!({
                    "ok": true,
                    "host_id": local_host_id,
                    "thread_id": meta.id,
                    "harness": meta.harness.code(),
                    "latest_seq": latest_seq,
                }))
            }
            METHOD_THREAD_CANCEL => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::Stop],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteThreadCancelParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                if let Some(ref del_id) = req.delegation_id {
                    match get_delegation(&self.db, del_id) {
                        Ok(Some(rec))
                            if rec.caller_principal == caller_principal
                                && self.delegation_visible_to_grant(&grant, &rec) =>
                        {
                            if let Some(ref child_tid) = rec.child_thread_id {
                                if let Err(reply) = self.authorize_peer_thread(
                                    &grant,
                                    child_tid,
                                    req.shared_workspace_id.as_deref(),
                                    now,
                                ) {
                                    return *reply;
                                }
                                self.handle_command(UiCommand::StopTurn {
                                    thread_id: child_tid.clone(),
                                });
                                self.remote_watch_subscribers.remove(child_tid);
                            }
                            let updated = mark_terminal(
                                &mut self.db,
                                &rec.id,
                                DelegationPhase::Cancelled,
                                None,
                                req.reason.as_deref(),
                                now,
                            )
                            .unwrap_or(rec);
                            PeerRpcControlReply::ok(serde_json::json!({
                                "ok": true,
                                "host_id": local_host_id,
                                "delegation": updated,
                            }))
                        }
                        Ok(Some(_)) | Ok(None) => PeerRpcControlReply::err(
                            404,
                            "not_found",
                            "resource not found",
                        ),
                        Err(err) => PeerRpcControlReply::err(
                            err.status_code(),
                            "store_error",
                            err.to_string(),
                        ),
                    }
                } else if let Some(ref req_id) = req.request_id {
                    match get_delegation_by_key(&self.db, &caller_principal, req_id) {
                        Ok(Some(rec)) if self.delegation_visible_to_grant(&grant, &rec) => {
                            if let Some(ref child_tid) = rec.child_thread_id {
                                if let Err(reply) = self.authorize_peer_thread(
                                    &grant,
                                    child_tid,
                                    req.shared_workspace_id.as_deref(),
                                    now,
                                ) {
                                    return *reply;
                                }
                                self.handle_command(UiCommand::StopTurn {
                                    thread_id: child_tid.clone(),
                                });
                                self.remote_watch_subscribers.remove(child_tid);
                            }
                            let updated = mark_terminal(
                                &mut self.db,
                                &rec.id,
                                DelegationPhase::Cancelled,
                                None,
                                req.reason.as_deref(),
                                now,
                            )
                            .unwrap_or(rec);
                            PeerRpcControlReply::ok(serde_json::json!({
                                "ok": true,
                                "host_id": local_host_id,
                                "delegation": updated,
                            }))
                        }
                        Ok(Some(_)) | Ok(None) => PeerRpcControlReply::err(
                            404,
                            "not_found",
                            "resource not found",
                        ),
                        Err(err) => PeerRpcControlReply::err(
                            err.status_code(),
                            "store_error",
                            err.to_string(),
                        ),
                    }
                } else if let Some(ref tid) = req.thread_id {
                    let (meta, _ws) = match self.authorize_peer_thread(
                        &grant,
                        tid,
                        req.shared_workspace_id.as_deref(),
                        now,
                    ) {
                        Ok(pair) => pair,
                        Err(reply) => return *reply,
                    };
                    self.handle_command(UiCommand::StopTurn {
                        thread_id: meta.id.clone(),
                    });
                    self.remote_watch_subscribers.remove(&meta.id);
                    PeerRpcControlReply::ok(serde_json::json!({
                        "ok": true,
                        "host_id": local_host_id,
                        "thread_id": meta.id,
                        "cancelled": true,
                    }))
                } else {
                    PeerRpcControlReply::err(
                        400,
                        "invalid_payload",
                        "thread_cancel requires delegation_id, request_id, or thread_id",
                    )
                }
            }
            METHOD_WATCH_REGISTER => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::Watch, PeerCapabilityKind::ReadThread],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteWatchRegisterParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let (meta, _ws) = match self.authorize_peer_thread(
                    &grant,
                    &req.target_thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                let wid = self.next_notice_id("rwatch");
                let ctx = self.build_target_settlement_context(&meta.id, &meta);
                let already_settled =
                    !ctx.has_pending_interactions
                        && !ctx.has_active_foreground_turn
                        && meta.state == ThreadRunState::Completed
                        && can_settle_watch_for_target(&ctx);
                if already_settled {
                    let cursor = self
                        .db
                        .read_thread_result(&meta.id, 64)
                        .ok()
                        .and_then(|v| v.result.map(|r| r.item_seq).or(v.latest_seq));
                    PeerRpcControlReply::ok(
                        serde_json::to_value(RemoteWatchRegisterResponse {
                            host_id: local_host_id,
                            watch_id: wid,
                            target_thread_id: meta.id,
                            already_terminal: true,
                            outcome: Some(WatchTerminalOutcome::Succeeded),
                            result_cursor_seq: cursor,
                            failure_reason: None,
                        })
                        .unwrap_or_else(|_| serde_json::json!({})),
                    )
                } else {
                    let timeout_ms = normalize_watch_timeout_ms(req.timeout_ms)
                        .ok()
                        .flatten()
                        .unwrap_or(crate::watch::DEFAULT_WATCH_TIMEOUT_MS);
                    let sub = RemoteWatchSubscriber {
                        caller_host_id: caller_host_id.to_string(),
                        target_thread_id: meta.id.clone(),
                        notify_thread_id: req.notify_thread_id,
                        delegation_request_id: req.delegation_request_id,
                        expires_at_ms: now.saturating_add(timeout_ms),
                    };
                    self.remote_watch_subscribers
                        .entry(meta.id.clone())
                        .or_default()
                        .push(sub);
                    PeerRpcControlReply::ok(
                        serde_json::to_value(RemoteWatchRegisterResponse {
                            host_id: local_host_id,
                            watch_id: wid,
                            target_thread_id: meta.id,
                            already_terminal: false,
                            outcome: None,
                            result_cursor_seq: None,
                            failure_reason: None,
                        })
                        .unwrap_or_else(|_| serde_json::json!({})),
                    )
                }
            }
            METHOD_WATCH_TERMINAL_CALLBACK => {
                let cb: WatchTerminalCallbackParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let norm_fp = match normalize_sha256_hex(&ctx.caller_fp) {
                    Ok(fp) => fp,
                    Err(_) => {
                        return PeerRpcControlReply::err(
                            403,
                            "permission_denied",
                            "invalid caller certificate fingerprint",
                        );
                    }
                };
                let peer_ok = self
                    .db
                    .get_paired_peer(caller_host_id)
                    .ok()
                    .flatten()
                    .is_some_and(|p| !p.revoked && constant_time_eq_ascii(&p.cert_sha256, &norm_fp));
                if !peer_ok {
                    return PeerRpcControlReply::err(
                        403,
                        "permission_denied",
                        "caller peer trust is revoked or fingerprint-mismatched",
                    );
                }
                let has_outbound_watch = list_watches(
                    &self.db,
                    &WatchListFilter {
                        target_thread_id: Some(cb.target_thread_id.clone()),
                        include_terminal: false,
                        limit: Some(20),
                        ..Default::default()
                    },
                )
                .ok()
                .is_some_and(|ws| {
                    ws.iter()
                        .any(|w| w.target_host_id.as_deref() == Some(caller_host_id))
                });
                let has_outbound_del = list_delegations(
                    &self.db,
                    &DelegationListFilter {
                        parent_thread_id: None,
                        child_thread_id: Some(cb.target_thread_id.clone()),
                        phase: Some(DelegationPhase::Accepted),
                        limit: Some(20),
                    },
                )
                .ok()
                .is_some_and(|dels| {
                    dels.iter()
                        .any(|d| d.target_host_id.as_deref() == Some(caller_host_id))
                });
                if !has_outbound_watch
                    && !has_outbound_del
                    && let Err(reply) =
                        self.authorize_peer_request(ctx, &[PeerCapabilityKind::Watch], now)
                {
                    return *reply;
                }
                self.handle_incoming_watch_terminal_callback(caller_host_id, cb, now)
            }
            METHOD_THREAD_TRANSCRIPT_SNAPSHOT => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::ReadThread],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: ThreadTranscriptSnapshotParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let (meta, _ws) = match self.authorize_peer_thread(
                    &grant,
                    &req.thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                if req.after_seq.is_some() && req.before_seq.is_some() {
                    return PeerRpcControlReply::err(
                        400,
                        "invalid_payload",
                        "after_seq and before_seq cannot be specified together",
                    );
                }
                let limit = req.limit.unwrap_or(100).clamp(1, 500);
                let page_res = if let Some(after) = req.after_seq {
                    self.db.load_transcript_after(&meta.id, after, limit)
                } else if let Some(before) = req.before_seq {
                    self.db.load_transcript_before(&meta.id, before, limit)
                } else {
                    self.db.load_transcript_tail(&meta.id, limit)
                };
                match page_res {
                    Ok(page) => PeerRpcControlReply::ok(
                        serde_json::to_value(page).unwrap_or_else(|_| serde_json::json!({})),
                    ),
                    Err(err) => PeerRpcControlReply::err(500, "store_error", err.to_string()),
                }
            }
            METHOD_AUTHORIZE_THREAD_VIEW => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::ReadThread],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: SubscribeThreadViewParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let (meta, ws) = match self.authorize_peer_thread(
                    &grant,
                    &req.thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                let limit = req
                    .tail_limit
                    .unwrap_or(DEFAULT_TRANSCRIPT_PAGE_SIZE)
                    .clamp(1, 500);
                let snapshot_res = if let Some(after) = req.after_seq {
                    self.db.load_transcript_after(&meta.id, after, limit)
                } else {
                    self.db.load_transcript_tail_to_latest_user(
                        &meta.id,
                        limit,
                        MAX_INITIAL_USER_BACKFILL_ITEMS,
                    )
                };
                match snapshot_res {
                    Ok(snapshot) => {
                        let pending_interactions = meta.pending_interactions.clone();
                        let summary = RemoteThreadSummary::from_local_summary(
                            &local_host_id,
                            &ws.shared_workspace_id,
                            &meta,
                        );
                        PeerRpcControlReply::ok(
                            serde_json::to_value(AuthorizedThreadViewSnapshot {
                                host_id: local_host_id,
                                project_id: ws.project_id,
                                grant_expires_at_ms: grant.expires_at_ms,
                                thread: summary,
                                snapshot,
                                pending_interactions,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    Err(err) => PeerRpcControlReply::err(500, "store_error", err.to_string()),
                }
            }
            METHOD_RESOLVE_INTERACTION => {
                let grant = match self.authorize_peer_request(ctx, &[], now) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteResolveInteractionParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let interaction_id =
                    match validate_opaque_remote_id("interaction_id", &req.interaction_id) {
                        Ok(v) => v,
                        Err(rej) => {
                            return PeerRpcControlReply::err(
                                rej.status_code,
                                rej.code,
                                rej.reason,
                            );
                        }
                    };
                let (meta, _ws) = match self.authorize_peer_thread(
                    &grant,
                    &req.thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                let card = match self.find_thread_interaction_card(&meta.id, &interaction_id) {
                    Ok(Some(c)) => c,
                    Ok(None) => {
                        return PeerRpcControlReply::err(
                            404,
                            "not_found",
                            "resource not found",
                        );
                    }
                    Err(err) => {
                        return PeerRpcControlReply::err(500, "store_error", err.to_string());
                    }
                };
                let required_cap = match &card.payload {
                    InteractionPayload::Approval(_) => PeerCapabilityKind::ResolveApproval,
                    InteractionPayload::Question(_) => PeerCapabilityKind::AnswerQuestion,
                };
                if !grant.has_capability(required_cap) {
                    return PeerRpcControlReply::err(
                        403,
                        "permission_denied",
                        format!(
                            "caller peer grant lacks required capability '{}'",
                            required_cap.code()
                        ),
                    );
                }
                if card.is_resolved() {
                    return PeerRpcControlReply::ok(
                        serde_json::to_value(RemoteResolveInteractionResponse {
                            host_id: local_host_id,
                            thread_id: meta.id,
                            interaction_id,
                            resolved: false,
                            already_resolved: true,
                            resolution: card.resolution,
                            state: meta.state,
                            pending_interaction_count: meta.pending_interactions.len(),
                            pending_interactions: meta.pending_interactions,
                        })
                        .unwrap_or_else(|_| serde_json::json!({})),
                    );
                }

                let resolve_action = match (&card.payload, req.action) {
                    (
                        InteractionPayload::Approval(_),
                        RemoteInteractionAction::Approval { approved, note },
                    ) => InteractionResolveAction::Approval { approved, note },
                    (
                        InteractionPayload::Question(_),
                        RemoteInteractionAction::Question { cancel: true, .. },
                    ) => InteractionResolveAction::CancelQuestion,
                    (
                        InteractionPayload::Question(detail),
                        RemoteInteractionAction::Question {
                            selected_options,
                            free_text,
                            cancel: false,
                        },
                    ) => {
                        let has_valid_option = selected_options
                            .iter()
                            .any(|opt_id| detail.options.iter().any(|o| o.id == *opt_id));
                        let has_valid_text = detail.allow_free_text
                            && free_text.as_deref().is_some_and(|s| !s.trim().is_empty());
                        if !has_valid_option && !has_valid_text {
                            return PeerRpcControlReply::err(
                                400,
                                "invalid_payload",
                                "question resolution requires at least one valid option, free_text, or cancel=true",
                            );
                        }
                        InteractionResolveAction::Question {
                            selected_options,
                            free_text,
                        }
                    }
                    (
                        InteractionPayload::Question(_),
                        RemoteInteractionAction::MultiQuestion { cancel: true, .. },
                    ) => InteractionResolveAction::CancelQuestion,
                    (
                        InteractionPayload::Question(detail),
                        RemoteInteractionAction::MultiQuestion {
                            answers,
                            cancel: false,
                        },
                    ) => {
                        let mut preview = detail.clone();
                        if preview.validate_and_apply_multi_answers(&answers).is_none() {
                            return PeerRpcControlReply::err(
                                400,
                                "invalid_payload",
                                "multi-question resolution requires valid answers for every question or cancel=true",
                            );
                        }
                        InteractionResolveAction::MultiQuestion { answers }
                    }
                    (
                        InteractionPayload::Approval(_),
                        RemoteInteractionAction::Question { .. }
                        | RemoteInteractionAction::MultiQuestion { .. },
                    ) => {
                        return PeerRpcControlReply::err(
                            400,
                            "invalid_payload",
                            format!(
                                "interaction '{interaction_id}' is an approval card, not a question"
                            ),
                        );
                    }
                    (InteractionPayload::Question(_), RemoteInteractionAction::Approval { .. }) => {
                        return PeerRpcControlReply::err(
                            400,
                            "invalid_payload",
                            format!(
                                "interaction '{interaction_id}' is a question card, not an approval"
                            ),
                        );
                    }
                };

                self.handle_resolve_interaction_command(
                    "PeerResolveInteraction",
                    meta.id.clone(),
                    interaction_id.clone(),
                    resolve_action,
                    now,
                );

                let updated_meta = self
                    .db
                    .get_thread_metadata(&meta.id, now)
                    .ok()
                    .flatten()
                    .unwrap_or(meta);
                let final_resolution = self
                    .find_thread_interaction_card(&updated_meta.id, &interaction_id)
                    .ok()
                    .flatten()
                    .and_then(|c| c.resolution);

                PeerRpcControlReply::ok(
                    serde_json::to_value(RemoteResolveInteractionResponse {
                        host_id: local_host_id,
                        thread_id: updated_meta.id,
                        interaction_id,
                        resolved: final_resolution.is_some(),
                        already_resolved: false,
                        resolution: final_resolution,
                        state: updated_meta.state,
                        pending_interaction_count: updated_meta.pending_interactions.len(),
                        pending_interactions: updated_meta.pending_interactions,
                    })
                    .unwrap_or_else(|_| serde_json::json!({})),
                )
            }
            METHOD_LIST_DIR => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::ReadFiles],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteListDirParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let workspace = match self.authorize_peer_workspace(&grant, &req.shared_workspace_id)
                {
                    Ok(ws) => ws,
                    Err(reply) => return *reply,
                };
                let limit = req.limit.unwrap_or(200).clamp(1, 500);
                let rel = req.relative_path.as_deref().unwrap_or("");
                match crate::peer::list_scoped_dir_entries(
                    std::path::Path::new(&workspace.local_path),
                    rel,
                    limit,
                ) {
                    Ok(listing) => {
                        let entries: Vec<RemoteDirEntry> = listing
                            .entries
                            .into_iter()
                            .map(|e| RemoteDirEntry {
                                name: e.name,
                                relative_path: e.relative_path,
                                is_dir: e.is_dir,
                                size_bytes: e.size_bytes,
                            })
                            .collect();
                        PeerRpcControlReply::ok(
                            serde_json::to_value(RemoteListDirResponse {
                                host_id: local_host_id,
                                shared_workspace_id: workspace.shared_workspace_id,
                                relative_path: listing.relative_path,
                                entries,
                                truncated: listing.truncated,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    Err(err) => scoped_fs_error_reply(err),
                }
            }
            METHOD_READ_FILE => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::ReadFiles],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteReadFileParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let workspace = match self.authorize_peer_workspace(&grant, &req.shared_workspace_id)
                {
                    Ok(ws) => ws,
                    Err(reply) => return *reply,
                };
                let max_bytes = req.max_bytes.unwrap_or(256 * 1024).clamp(1, 512 * 1024);
                match crate::peer::read_scoped_file_bounded(
                    std::path::Path::new(&workspace.local_path),
                    &req.relative_path,
                    max_bytes,
                ) {
                    Ok(read) => {
                        let (content, is_binary) =
                            decode_scoped_file_preview(&read.relative_path, &read.bytes);
                        PeerRpcControlReply::ok(
                            serde_json::to_value(RemoteReadFileResponse {
                                host_id: local_host_id,
                                shared_workspace_id: workspace.shared_workspace_id,
                                relative_path: read.relative_path,
                                content,
                                total_bytes: read.total_bytes,
                                truncated: if is_binary { false } else { read.truncated },
                                is_binary,
                            })
                            .unwrap_or_else(|_| serde_json::json!({})),
                        )
                    }
                    Err(err) => scoped_fs_error_reply(err),
                }
            }
            METHOD_LIST_CHANGES => {
                let grant = match self.authorize_peer_request(
                    ctx,
                    &[PeerCapabilityKind::ReadDiff],
                    now,
                ) {
                    Ok(g) => g,
                    Err(reply) => return *reply,
                };
                let req: RemoteListChangesParams = match parse_strict_rpc_params(params) {
                    Ok(v) => v,
                    Err(reply) => return *reply,
                };
                let (meta, workspace) = match self.authorize_peer_thread(
                    &grant,
                    &req.thread_id,
                    req.shared_workspace_id.as_deref(),
                    now,
                ) {
                    Ok(pair) => pair,
                    Err(reply) => return *reply,
                };
                let confirmed_files = match self.collect_persisted_confirmed_changes(&meta.id) {
                    Ok(files) => files,
                    Err(err) => {
                        return PeerRpcControlReply::err(500, "store_error", err.to_string());
                    }
                };
                let changes: Vec<RemoteChangeSummary> = confirmed_files
                    .iter()
                    .filter_map(|f| sanitize_remote_change_summary(&workspace.local_path, f))
                    .collect();
                PeerRpcControlReply::ok(
                    serde_json::to_value(RemoteListChangesResponse {
                        host_id: local_host_id,
                        shared_workspace_id: workspace.shared_workspace_id,
                        thread_id: meta.id,
                        changes,
                    })
                    .unwrap_or_else(|_| serde_json::json!({})),
                )
            }
            other => PeerRpcControlReply::err(
                404,
                "unknown_method",
                format!("unsupported Peer RPC method '{other}'"),
            ),
        }
    }

    fn collect_persisted_confirmed_changes(
        &self,
        thread_id: &str,
    ) -> Result<Vec<UnifiedDiffFile>, crate::store::StoreError> {
        let turn_changes = self.db.load_thread_turn_changes(thread_id)?;
        if !turn_changes.is_empty() {
            return Ok(turn_changes);
        }
        const MAX_CHANGE_SCAN_PAGES: usize = 20;
        let mut pages: Vec<Vec<ToolCallRecord>> = Vec::new();
        let mut before_seq: Option<i64> = None;
        for _ in 0..MAX_CHANGE_SCAN_PAGES {
            let page = match before_seq {
                None => self.db.load_transcript_tail(thread_id, 500)?,
                Some(seq) => self.db.load_transcript_before(thread_id, seq, 500)?,
            };
            let tools: Vec<ToolCallRecord> = page
                .items
                .into_iter()
                .filter_map(|entry| match entry.item {
                    TranscriptItem::ToolCall(rec) => Some(rec),
                    _ => None,
                })
                .collect();
            pages.push(tools);
            if !page.has_more {
                break;
            }
            match page.earliest_seq {
                Some(seq) if before_seq.is_none_or(|prev| seq < prev) => {
                    before_seq = Some(seq);
                }
                _ => break,
            }
        }
        pages.reverse();
        let all_tools: Vec<ToolCallRecord> = pages.into_iter().flatten().collect();
        Ok(crate::model::aggregate_confirmed_file_changes(
            all_tools.iter(),
        ))
    }

    fn find_thread_interaction_card(
        &self,
        thread_id: &str,
        interaction_id: &str,
    ) -> Result<Option<crate::model::InteractionCard>, crate::store::StoreError> {
        let mut before_seq: Option<i64> = None;
        loop {
            let page = match before_seq {
                None => self.db.load_transcript_tail(thread_id, 500)?,
                Some(seq) => self.db.load_transcript_before(thread_id, seq, 500)?,
            };
            for entry in page.items.iter().rev() {
                if let TranscriptItem::Interaction { card, .. } = &entry.item
                    && card.id == interaction_id
                {
                    return Ok(Some(card.clone()));
                }
            }
            if !page.has_more {
                return Ok(None);
            }
            match page.earliest_seq {
                Some(seq) if before_seq.is_none_or(|prev| seq < prev) => {
                    before_seq = Some(seq);
                }
                _ => return Ok(None),
            }
        }
    }

    pub(super) fn has_remote_watch_for_target(&self, target_thread_id: &str) -> bool {
        self.remote_watch_subscribers
            .get(target_thread_id)
            .is_some_and(|subs| !subs.is_empty())
    }

    pub(super) fn dispatch_remote_watch_terminal_callbacks(
        &mut self,
        target_thread_id: &str,
        outcome: WatchTerminalOutcome,
        result_cursor_seq: Option<i64>,
        reason: Option<&str>,
        now: i64,
    ) {
        let Some(subs) = self.remote_watch_subscribers.remove(target_thread_id) else {
            return;
        };
        let rt = self.peer_net.handle();
        let connector = self.peer_mtls_connector();
        let tx = self.async_result_tx.clone();
        let peer_shared = Arc::clone(&self.peer_shared);
        for sub in subs {
            if sub.expires_at_ms <= now {
                continue;
            }
            let Ok(dial_target) = self.peer_dial_target_for_host(&sub.caller_host_id) else {
                continue;
            };
            let callback = WatchTerminalCallbackParams {
                target_thread_id: sub.target_thread_id,
                notify_thread_id: sub.notify_thread_id,
                delegation_request_id: sub.delegation_request_id,
                outcome,
                result_cursor_seq,
                failure_reason: reason.map(str::to_string),
            };
            let conn = connector.clone();
            let tx_c = tx.clone();
            let shared_c = Arc::clone(&peer_shared);
            let host_id = dial_target.host_id.clone();
            rt.spawn(async move {
                if let Ok(transport) =
                    send_watch_terminal_callback(conn, dial_target, callback).await
                    && shared_c.set_peer_active_transport(&host_id, transport)
                {
                    let _ = tx_c.send(WorkerAsyncResult::PeerTransportObserved { host_id, transport });
                }
            });
        }
    }

    fn handle_incoming_watch_terminal_callback(
        &mut self,
        remote_host_id: &str,
        cb: WatchTerminalCallbackParams,
        now: i64,
    ) -> PeerRpcControlReply {
        // Synchronize matching local Accepted remote delegation to terminal phase if present.
        let terminal_phase = match cb.outcome {
            WatchTerminalOutcome::Succeeded => DelegationPhase::Succeeded,
            WatchTerminalOutcome::Failed | WatchTerminalOutcome::TimedOut => {
                DelegationPhase::Failed
            }
            WatchTerminalOutcome::Cancelled | WatchTerminalOutcome::Interrupted => {
                DelegationPhase::Cancelled
            }
        };
        if let Ok(accepted_dels) = list_delegations(
            &self.db,
            &DelegationListFilter {
                parent_thread_id: None,
                child_thread_id: Some(cb.target_thread_id.clone()),
                phase: Some(DelegationPhase::Accepted),
                limit: Some(20),
            },
        ) {
            for del in accepted_dels {
                if del.target_host_id.as_deref() == Some(remote_host_id) {
                    let _ = mark_terminal(
                        &mut self.db,
                        &del.id,
                        terminal_phase,
                        cb.result_cursor_seq,
                        cb.failure_reason.as_deref(),
                        now,
                    );
                }
            }
        }

        let settled = match settle_armed_watches_for_remote_target(
            &mut self.db,
            remote_host_id,
            &cb.target_thread_id,
            cb.outcome,
            cb.result_cursor_seq,
            cb.failure_reason.as_deref(),
            now,
        ) {
            Ok(list) => list,
            Err(err) => {
                return PeerRpcControlReply::err(err.status_code(), "watch_error", err.to_string());
            }
        };

        let mut parents: Vec<String> = Vec::new();
        for w in &settled {
            if !parents.contains(&w.notify_thread_id) {
                parents.push(w.notify_thread_id.clone());
            }
        }
        for parent_tid in parents {
            self.drain_pending_watches_for_parent(&parent_tid, now);
        }

        PeerRpcControlReply::ok(serde_json::json!({
            "ok": true,
            "settled_watches": settled.len(),
            "remote_host_id": remote_host_id,
            "target_thread_id": cb.target_thread_id,
        }))
    }
}

fn scoped_fs_error_reply(err: crate::peer::ScopedFsError) -> PeerRpcControlReply {
    let status = match &err {
        crate::peer::ScopedFsError::NotFound => 404,
        crate::peer::ScopedFsError::PathEscapesRoot
        | crate::peer::ScopedFsError::SymlinkOrReparseForbidden => 403,
        crate::peer::ScopedFsError::InvalidPath { .. }
        | crate::peer::ScopedFsError::NotAFile
        | crate::peer::ScopedFsError::NotADirectory
        | crate::peer::ScopedFsError::TooLarge { .. } => 400,
        crate::peer::ScopedFsError::IoError => 500,
    };
    PeerRpcControlReply::err(status, err.error_code(), err.remote_message())
}

fn decode_scoped_file_preview(relative_path: &str, bytes: &[u8]) -> (String, bool) {
    if crate::model::files::is_known_binary_extension(std::path::Path::new(relative_path))
        || crate::model::files::looks_like_binary_bytes(bytes)
    {
        return (String::new(), true);
    }
    match crate::model::files::decode_bounded_utf8(bytes) {
        Some(text) => (text, false),
        None => (String::new(), true),
    }
}

fn sanitize_remote_change_path(project_root: &str, raw_path: &str) -> Option<String> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let norm_raw = trimmed
        .strip_prefix(r"\\?\")
        .unwrap_or(trimmed)
        .replace('\\', "/");
    let norm_root = project_root
        .trim()
        .strip_prefix(r"\\?\")
        .unwrap_or(project_root.trim())
        .replace('\\', "/");
    let norm_root = norm_root.trim_end_matches('/');

    let candidate = if !norm_root.is_empty() {
        let root_with_slash = format!("{norm_root}/");
        if norm_raw.len() > root_with_slash.len()
            && norm_raw
                .get(..root_with_slash.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(&root_with_slash))
        {
            &norm_raw[root_with_slash.len()..]
        } else {
            norm_raw.as_str()
        }
    } else {
        norm_raw.as_str()
    };

    let cleaned = candidate.trim_start_matches("./");
    if cleaned.is_empty()
        || cleaned.starts_with('/')
        || cleaned.contains(':')
        || cleaned.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return None;
    }
    let mut parts = Vec::new();
    for seg in cleaned.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return None;
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn sanitize_remote_change_summary(
    project_root: &str,
    file: &UnifiedDiffFile,
) -> Option<RemoteChangeSummary> {
    if !file.confirmed {
        return None;
    }
    let relative_path = sanitize_remote_change_path(project_root, &file.path)?;
    const MAX_REMOTE_DIFF_PREVIEW_BYTES: usize = 32 * 1024;
    let diff_preview = if file.hunks.is_empty() {
        None
    } else {
        let mut raw = String::new();
        for hunk in &file.hunks {
            if !raw.is_empty() {
                raw.push('\n');
            }
            raw.push_str(&hunk.header);
            for line in &hunk.lines {
                raw.push('\n');
                let prefix = match line.kind {
                    crate::model::DiffLineKind::Added => '+',
                    crate::model::DiffLineKind::Removed => '-',
                    crate::model::DiffLineKind::Context => ' ',
                };
                raw.push(prefix);
                raw.push_str(&line.content);
            }
            if raw.len() >= MAX_REMOTE_DIFF_PREVIEW_BYTES {
                break;
            }
        }
        let norm_root_slash = project_root
            .trim()
            .strip_prefix(r"\\?\")
            .unwrap_or(project_root.trim())
            .replace('\\', "/");
        let sanitized = if !project_root.trim().is_empty() {
            raw.replace(project_root.trim(), "")
                .replace(norm_root_slash.as_str(), "")
        } else {
            raw
        };
        let (bounded, _) = truncate_utf8_bytes(&sanitized, MAX_REMOTE_DIFF_PREVIEW_BYTES);
        (!bounded.trim().is_empty()).then(|| bounded.to_string())
    };
    Some(RemoteChangeSummary {
        relative_path,
        additions: file.additions,
        deletions: file.deletions,
        diff_preview,
    })
}

fn parse_strict_rpc_params<T: serde::de::DeserializeOwned>(
    params: serde_json::Value,
) -> Result<T, Box<PeerRpcControlReply>> {
    serde_json::from_value(params).map_err(|err| {
        let msg = err.to_string();
        if msg.contains("unknown field") {
            Box::new(PeerRpcControlReply::err(400, "unknown_field", msg))
        } else {
            Box::new(PeerRpcControlReply::err(400, "invalid_payload", msg))
        }
    })
}

pub(super) async fn connect_peer_and_report_transport(
    connector: &PeerMtlsConnector,
    target: &PeerDialTarget,
    peer_shared: &Arc<PeerRuntimeShared>,
    async_result_tx: &Sender<WorkerAsyncResult>,
) -> Result<PeerRpcClient, PeerRpcError> {
    let connected = connect_peer_with_fallback(connector, target).await?;
    if peer_shared.set_peer_active_transport(&target.host_id, connected.transport) {
        let _ = async_result_tx.send(WorkerAsyncResult::PeerTransportObserved {
            host_id: target.host_id.clone(),
            transport: connected.transport,
        });
    }
    Ok(connected.client)
}
