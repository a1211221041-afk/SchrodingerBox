use gpui::{Context, Window};
use workbench_core::command::{CoreEvent, UiCommand};
use workbench_core::lifecycle::DisconnectBannerState;
use workbench_core::model::{
    AgyModeOption, DEFAULT_TRANSCRIPT_PAGE_SIZE, HarnessKind, ThreadRunState, TranscriptItem,
    WorkbenchStore, is_watch_wake_prompt_text,
};
use workbench_core::peer::RemoteThreadViewUpdate;

use crate::sidebar::PeerModalFeedback;

use super::{WorkbenchShell, extract_remote_error_host_id};

// Preserve zero-warning compilation without modifying `layout/mod.rs` (owned by parallel WO-070)
// after migrating the tray-quit card out of `right_panel/mod.rs`.
const _: fn(&mut WorkbenchShell, &mut Context<WorkbenchShell>) =
    WorkbenchShell::request_explicit_quit;

impl WorkbenchShell {
    pub(super) fn apply_sequenced_event_batch(
        &mut self,
        batch: Vec<workbench_core::command::SequencedEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut needs_notify = false;
        for raw_ev in batch {
            let Some(accepted) = self.event_seq_guard.accept(raw_ev) else {
                continue;
            };
            if self.apply_core_event(accepted.event, window, cx) {
                needs_notify = true;
            }
        }
        if needs_notify {
            cx.notify();
        }
    }

    fn apply_core_event(
        &mut self,
        event: CoreEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        enum SettingsPostSync {
            None,
            Event(crate::settings::SettingsEvent),
            RefreshSnapshot,
            RefreshWorkspaces,
            RefreshMemory,
            RefreshArchived,
        }

        let post_sync = match &event {
            CoreEvent::InitialStateLoaded(_)
            | CoreEvent::WorkspaceRemoved { .. } => SettingsPostSync::RefreshSnapshot,
            CoreEvent::WorkspaceOpened { .. }
            | CoreEvent::ProjectWorktreePolicyUpdated { .. }
            | CoreEvent::LocalSessionsImported(_) => SettingsPostSync::RefreshWorkspaces,
            CoreEvent::MemoryTelemetryUpdated(_) => SettingsPostSync::RefreshMemory,
            CoreEvent::ThreadArchived { .. }
            | CoreEvent::ThreadUnarchived { .. }
            | CoreEvent::ArchivedThreadsLoaded(_)
            | CoreEvent::ArchivedThreadsPurged { .. } => SettingsPostSync::RefreshArchived,
            CoreEvent::ThreadTitleUpdated { thread_id, .. }
                if self.store.is_thread_archived(thread_id)
                    || self
                        .store
                        .archived_threads
                        .iter()
                        .any(|r| r.thread.parent_thread_id.as_deref() == Some(thread_id.as_str())) =>
            {
                SettingsPostSync::RefreshArchived
            }
            _ => match crate::settings::filter_core_event_for_settings(
                &event,
                &self.store,
                self.theme_mode,
            ) {
                Some(ev) => SettingsPostSync::Event(ev),
                None => SettingsPostSync::None,
            },
        };

        // A resident preview is a second, read-only projection. Invalidate at message
        // boundaries, not per token. Never change the selected request on a background event.
        let invalidate = match &event {
            CoreEvent::ThreadStateUpdated { thread_id, .. } => Some(thread_id),
            CoreEvent::InteractionRequested { updated_thread, .. } => Some(&updated_thread.id),
            CoreEvent::ThreadTailPageLoaded { thread, .. }
            | CoreEvent::ThreadSelected { thread, .. } => Some(&thread.id),
            _ => None,
        };
        if let Some(id) = invalidate {
            self.right_files.panel.pages.remove(id);
            self.right_files.panel.older.remove(id);
        }
        let changed = self.apply_core_event_inner(event, window, cx);

        match post_sync {
            SettingsPostSync::None => {}
            SettingsPostSync::Event(ev) => crate::push_settings_event(ev, cx),
            SettingsPostSync::RefreshSnapshot => {
                let snap = self.build_settings_snapshot(cx);
                crate::push_settings_event(
                    crate::settings::SettingsEvent::SnapshotReplaced(Box::new(snap)),
                    cx,
                );
            }
            SettingsPostSync::RefreshWorkspaces => {
                crate::push_settings_event(
                    crate::settings::SettingsEvent::WorkspacesUpdated {
                        projects: self.store.workspaces.clone(),
                        active_workspace_id: (!self.store.active_workspace_id.is_empty())
                            .then(|| self.store.active_workspace_id.clone()),
                    },
                    cx,
                );
            }
            SettingsPostSync::RefreshMemory => {
                crate::push_settings_event(
                    crate::settings::SettingsEvent::MemoryTelemetryUpdated(
                        self.store.memory_readings.clone(),
                    ),
                    cx,
                );
            }
            SettingsPostSync::RefreshArchived => {
                crate::push_settings_event(
                    crate::settings::SettingsEvent::ArchivedThreadsUpdated(
                        self.store.archived_threads.clone(),
                    ),
                    cx,
                );
            }
        }

        changed
    }

    fn apply_core_event_inner(
        &mut self,
        event: CoreEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match event {
            CoreEvent::InitialStateLoaded(snapshot) => {
                if !snapshot.harness_defaults.is_empty()
                    && cx.has_global::<crate::theme::UiPreferencesState>()
                {
                    let _ = crate::theme::hydrate_harness_defaults_if_unset(
                        &snapshot.harness_defaults,
                        cx,
                    );
                }
                let explicit_override = self
                    .lifecycle_mode_explicit
                    .then_some(self.store.background_host_mode);
                self.sync_pinned_threads_to_store(cx);
                self.store.apply_initial_snapshot(snapshot);
                if let Some(bg_override) = explicit_override {
                    self.store.set_background_host_mode(bg_override);
                }
                let effective_bg = self.store.background_host_mode;
                crate::sync_app_background_host_mode(cx, effective_bg);
                let relay_val = self.store.peer_relay_url.clone().unwrap_or_default();
                self.relay_url_input
                    .update(cx, |input, cx| input.set_value(relay_val, window, cx));
                self.initial_state_loaded = true;
                if let Some(active_key) = self.active_displayed_thread_pref_key() {
                    self.mark_thread_viewed_on_switch(&active_key, cx);
                }
                if !self.pending_session_tab_reconcile_after_hydrate {
                    self.reconcile_session_tabs_after_initial_load(window, cx);
                }
                if self.is_new_session_draft() {
                    let harness = if let Some(explicit) = self.app_recent_harness {
                        explicit
                    } else {
                        let active_ws = self.store.active_workspace_id.clone();
                        self.resolved_default_harness_for(&active_ws, cx)
                    };
                    if self.store.selected_new_thread_harness != harness {
                        self.store.set_new_thread_harness(harness);
                    }
                    if self.model_sync.user_picked_in_draft(harness).is_none() {
                        self.apply_new_session_default_model_policy(harness, cx);
                    }
                    if self.model_sync.user_picked_thinking_in_draft(harness).is_none() {
                        self.apply_new_session_default_thinking_policy(harness, cx);
                    }
                    self.apply_new_session_default_mode_policy(harness, cx);
                    let _ = self.auto_sync_new_session_harness_models(harness, cx);
                    if harness == HarnessKind::Agy
                        && !self.is_one_shot_automation
                        && self.store.agy_quota.is_none()
                        && !self.store.agy_quota_refreshing
                    {
                        self.refresh_agy_quota(false, cx);
                    }
                }
                self.sync_composer_from_store_draft(window, cx);
                self.sync_right_files_workspace_state(cx);
                if !self.is_one_shot_automation {
                    self.ensure_slash_sources_loaded(cx);
                }
                true
            }
            CoreEvent::PinnedThreadsHydrated { threads } => {
                self.store.apply_hydrated_pinned_threads(threads);
                if self.pending_session_tab_reconcile_after_hydrate && self.initial_state_loaded {
                    self.pending_session_tab_reconcile_after_hydrate = false;
                    self.reconcile_session_tabs_after_initial_load(window, cx);
                }
                true
            }
            CoreEvent::WorkspaceOpened { project, projects } => {
                let opened_ws_id = project.id.clone();
                let prev_ws_id = self.store.active_workspace_id.clone();
                let was_remote_new_draft = self.store.remote_new_thread_draft.is_some();
                let is_empty_state = self.is_new_session_draft();
                self.store.apply_workspace_opened(project, projects);
                self.unhide_workspace_in_sidebar(&opened_ws_id, cx);
                if was_remote_new_draft {
                    self.sync_composer_from_store_draft(window, cx);
                }
                if is_empty_state && prev_ws_id != opened_ws_id {
                    if self.empty_drafts.switch_empty_workspace(
                        &mut self.store,
                        &mut self.confirmed_slash_commands,
                        &prev_ws_id,
                        &opened_ws_id,
                    ) {
                        let payload = self.store.draft_payload_for(None);
                        self.dispatch_core_command(UiCommand::SaveDraft { payload });
                        self.sync_composer_from_store_draft(window, cx);
                    }
                    let harness = self.resolved_default_harness_for(&opened_ws_id, cx);
                    self.enter_new_session_harness(harness, false, cx);
                }
                self.mention_pinned_loaded_key = None;
                self.sync_right_files_workspace_state(cx);
                if !self.is_one_shot_automation {
                    self.ensure_slash_sources_loaded(cx);
                }
                true
            }
            CoreEvent::WorkspaceRemoved {
                project_id,
                migrated_threads,
                projects,
                shared_workspaces,
            } => {
                self.store
                    .apply_workspace_removed(&project_id, projects, shared_workspaces);
                crate::theme::set_hidden_workspace_preference(project_id, false, cx);
                if migrated_threads > 0 {
                    self.unhide_workspace_in_sidebar(
                        workbench_core::model::UNCATEGORIZED_WORKSPACE_ID,
                        cx,
                    );
                }
                self.mention_pinned_loaded_key = None;
                self.sync_right_files_workspace_state(cx);
                let msg = if migrated_threads > 0 {
                    format!("已移除工作区，{migrated_threads} 条历史会话已安全迁移至「未分类」")
                } else {
                    "已移除工作区".to_string()
                };
                self.show_toast(crate::theme::ToastTone::Success, msg, cx);
                true
            }
            CoreEvent::ThreadCreated { thread, tail_page } => {
                self.cold_start_ignition.interrupt();
                let created_tid = thread.id.clone();
                let created_ws_id = thread.workspace_id.clone();
                self.store.apply_thread_tail_page(thread, tail_page, None);
                self.unhide_workspace_in_sidebar(&created_ws_id, cx);
                self.on_session_tab_opened_key(&crate::theme::local_thread_pref_key(&created_tid), cx);
                self.mention_pinned_loaded_key = None;
                self.reset_transcript_for_thread_switch(None, window, cx);
                self.ensure_question_inputs_for_active_thread(window, cx);
                self.sync_composer_from_store_draft(window, cx);
                true
            }
            CoreEvent::ThreadSelected {
                thread,
                tail_page,
                draft,
                usage,
            } => {
                if self.store.active_thread_id.as_deref() != Some(thread.id.as_str()) {
                    return false;
                }
                let selected_tid = thread.id.clone();
                if let Some(usage_snap) = usage {
                    self.store.apply_thread_usage_updated(&selected_tid, usage_snap);
                }
                self.cold_start_ignition.interrupt();
                self.store.apply_thread_tail_page(thread, tail_page, draft);
                self.mention_pinned_loaded_key = None;
                let focused_id = self.store.focused_interaction_id.clone();
                let pending_anchor_jump = self
                    .pending_prompt_anchor_jump
                    .take()
                    .filter(|(tid, _, _)| tid == &selected_tid);
                self.reset_transcript_for_thread_switch(focused_id.as_deref(), window, cx);
                if let Some((tid, target_item_id, _)) = pending_anchor_jump {
                    let _ = self.reveal_and_highlight_prompt_anchor(&tid, &target_item_id, cx);
                } else {
                    let _ = self.reveal_active_search_jump_target(cx);
                }
                self.ensure_question_inputs_for_active_thread(window, cx);
                self.sync_composer_from_store_draft(window, cx);
                self.request_thread_prompt_anchors(&selected_tid);
                true
            }
            CoreEvent::ThreadTailPageLoaded { thread, tail_page } => {
                let target_tid = thread.id.clone();
                let effective_phase = self
                    .store
                    .effective_delegation_phase(&target_tid, thread.delegation_phase);
                let prev_delegation_failed = self
                    .store
                    .threads
                    .iter()
                    .find(|t| t.id == target_tid)
                    .is_some_and(|t| {
                        t.delegation_phase
                            == Some(workbench_core::delegation::DelegationPhase::Failed)
                    });
                let now_delegation_failed =
                    effective_phase == Some(workbench_core::delegation::DelegationPhase::Failed);
                if self
                    .editing_user_message
                    .as_ref()
                    .is_some_and(|(tid, _)| tid == &target_tid)
                {
                    self.editing_user_message = None;
                    self.editing_user_message_submitting = false;
                }
                if self.store.active_thread_id.as_deref() == Some(target_tid.as_str()) {
                    self.store.apply_thread_tail_page(thread, tail_page, None);
                    self.mention_pinned_loaded_key = None;
                    self.question_inputs.clear();
                    self.question_textareas.clear();
                    self.reset_transcript_for_thread_switch(None, window, cx);
                    self.ensure_question_inputs_for_active_thread(window, cx);
                    self.request_thread_prompt_anchors(&target_tid);
                } else if let Some(existing) =
                    self.store.threads.iter_mut().find(|t| t.id == target_tid)
                {
                    existing.native_session_id = thread.native_session_id;
                    existing.state = thread.state;
                    existing.delegation_phase = effective_phase;
                    existing.updated_at_ms = thread.updated_at_ms;
                    existing.updated_label = thread.updated_label;
                    existing.pending_interactions = thread.pending_interactions;
                    existing.total_transcript_items = tail_page.total_items;
                    existing.transcript.clear();
                    existing.transcript_loaded = false;
                    existing.earliest_loaded_seq = None;
                    existing.latest_loaded_seq = None;
                    existing.has_newer_history = false;
                }
                if !prev_delegation_failed && now_delegation_failed {
                    self.record_turn_finished_for_unread(
                        crate::theme::local_thread_pref_key(&target_tid),
                        crate::theme::TurnOutcome::Failed,
                        cx,
                    );
                }
                true
            }
            CoreEvent::SearchResults(page) => {
                // F2: Match full `(query, inbox_only, page_size)` so palette searches (page_size 20)
                // NEVER clobber sidebar tree pagination (page_size 50) even when queries match or
                // when the palette was closed while a search was in flight.
                let is_palette_sized = page.page_size == super::palette::PALETTE_SEARCH_PAGE_SIZE;
                if is_palette_sized {
                    if self.palette.open
                        && !page.inbox_only
                        && !super::palette::is_palette_command_mode(&self.palette.query)
                        && self.palette.awaiting_query.as_deref() == Some(page.query.as_str())
                    {
                        self.palette.apply_search_page(&page);
                        return true;
                    }
                    return false;
                }
                if self.sidebar_search_awaiting_result
                    && page.query == self.store.filter.search_query
                    && page.inbox_only == self.store.filter.inbox_only
                {
                    self.sidebar_search_awaiting_result = false;
                    let append = page.page > 0;
                    self.store.apply_search_page(page, append);
                    true
                } else if page.query == self.store.filter.search_query
                    && page.inbox_only == self.store.filter.inbox_only
                {
                    let append = page.page > 0;
                    self.store.apply_search_page(page, append);
                    true
                } else {
                    false
                }
            }
            CoreEvent::OlderTranscriptPageLoaded(page) => {
                let inspector = &mut self.right_files.panel;
                if inspector.fetching.remove(&page.thread_id) {
                    if page.has_more
                        && let Some(seq) = page.earliest_seq
                    {
                        inspector.older.insert(page.thread_id.clone(), seq);
                    } else {
                        inspector.older.remove(&page.thread_id);
                    }
                    let mut items: Vec<_> = page.items.into_iter().map(|i| i.item).collect();
                    if let Some(mut newer) = inspector.pages.remove(&page.thread_id) {
                        items.append(&mut newer);
                    }
                    inspector.pages.insert(page.thread_id, items);
                    return true;
                }
                if self.store.active_thread_id.as_deref() != Some(page.thread_id.as_str()) {
                    if self
                        .pending_prompt_anchor_jump
                        .as_ref()
                        .is_some_and(|(tid, _, _)| tid == &page.thread_id)
                    {
                        self.pending_prompt_anchor_jump = None;
                    }
                    if self
                        .pending_library_asset_jump
                        .as_ref()
                        .is_some_and(|p| p.matches_local(&page.thread_id))
                    {
                        self.pending_library_asset_jump = None;
                    }
                    return false;
                }
                let page_thread_id = page.thread_id.clone();
                let fallback_top = self
                    .pending_history_anchor
                    .take()
                    .filter(|(tid, _)| tid == &page_thread_id)
                    .and_then(|(_, snap)| snap);
                let prepended = self.store.apply_older_transcript_page(page);
                if prepended > 0
                    && let Some(thread) = self.store.active_display_thread()
                {
                    self.transcript
                        .apply_history_prepend(thread, prepended, fallback_top);
                    self.ensure_question_inputs_for_active_thread(window, cx);
                }
                let pending_target = self
                    .pending_prompt_anchor_jump
                    .as_ref()
                    .filter(|(tid, _, _)| tid == &page_thread_id)
                    .map(|(tid, item_id, _)| (tid.clone(), item_id.clone()));
                if let Some((tid, target_item_id)) = pending_target {
                    let target_now_loaded = self
                        .store
                        .active_display_thread()
                        .filter(|t| t.id == tid)
                        .is_some_and(|t| t.find_transcript_item_index(&target_item_id).is_some());
                    if target_now_loaded {
                        self.pending_prompt_anchor_jump = None;
                        let _ = self.reveal_and_highlight_prompt_anchor(&tid, &target_item_id, cx);
                    } else if self
                        .store
                        .active_display_thread()
                        .is_none_or(|t| !t.has_more_history())
                    {
                        self.pending_prompt_anchor_jump = None;
                    }
                }
                let pending_asset = self
                    .pending_library_asset_jump
                    .as_ref()
                    .is_some_and(|p| p.matches_local(&page_thread_id));
                if pending_asset {
                    if self.reveal_active_search_jump_target(cx) {
                        self.pending_library_asset_jump = None;
                    } else if self
                        .store
                        .active_display_thread()
                        .is_none_or(|t| !t.has_more_history())
                    {
                        self.pending_library_asset_jump = None;
                    }
                }
                true
            }
            CoreEvent::NewerTranscriptPageLoaded(page) => {
                if self.pending_newer_history_thread.as_deref() == Some(page.thread_id.as_str()) {
                    self.pending_newer_history_thread = None;
                }
                if self.store.active_thread_id.as_deref() != Some(page.thread_id.as_str()) {
                    return false;
                }
                let anchor_before = self
                    .store
                    .active_display_thread()
                    .and_then(|thread| self.transcript.top_anchor_snapshot(thread));
                let appended = self.store.apply_newer_transcript_page(page);
                if appended > 0
                    && let Some(thread) = self.store.active_display_thread()
                {
                    self.transcript
                        .apply_history_append(thread, anchor_before);
                    self.ensure_question_inputs_for_active_thread(window, cx);
                }
                true
            }
            CoreEvent::ThreadPromptAnchorsLoaded { thread_id, anchors } => {
                let is_active = self.store.active_thread_id.as_deref() == Some(thread_id.as_str());
                self.store.apply_thread_prompt_anchors(thread_id, anchors);
                is_active
            }
            CoreEvent::PayloadChunkLoaded(slice) => {
                let thread_id = slice.thread_id.clone();
                if let Some(row_idx) = self.store.apply_payload_slice(slice)
                    && self.store.active_thread_id.as_deref() == Some(thread_id.as_str())
                {
                    self.transcript.remeasure_item(row_idx);
                }
                true
            }
            CoreEvent::DraftSaved { .. } => false,
            CoreEvent::ThreadConfigUpdated {
                thread_id,
                model_id,
                thinking_level,
            } => {
                self.store
                    .apply_thread_config_updated(&thread_id, model_id, thinking_level);
                true
            }
            CoreEvent::NativeSessionUpdated {
                thread_id,
                native_session_id,
            } => {
                self.store
                    .apply_native_session_updated(&thread_id, native_session_id);
                true
            }
            CoreEvent::NativeSessionFileUpdated {
                thread_id,
                native_session_file,
            } => {
                self.store
                    .apply_native_session_file_updated(&thread_id, native_session_file);
                true
            }
            CoreEvent::ThreadTitleUpdated { thread_id, title } => {
                self.store.apply_thread_title_updated(&thread_id, title);
                true
            }
            CoreEvent::SessionModeUpdated { thread_id, mode_id } => {
                let is_codex = self
                    .store
                    .threads
                    .iter()
                    .find(|t| t.id == thread_id)
                    .is_some_and(|t| t.harness == HarnessKind::Codex);
                let normalized = if is_codex {
                    workbench_core::model::normalize_codex_permission_mode(&mode_id)
                        .unwrap_or_else(|| AgyModeOption::normalize_mode_id(&mode_id))
                } else {
                    AgyModeOption::normalize_mode_id(&mode_id)
                };
                let changed = self
                    .store
                    .apply_session_mode_updated(&thread_id, normalized.clone());
                let cleared_pending = self
                    .pending_agy_mode_switch
                    .as_ref()
                    .is_some_and(|(tid, pending_mode)| {
                        if tid != &thread_id {
                            return false;
                        }
                        let pending_norm = if is_codex {
                            workbench_core::model::normalize_codex_permission_mode(pending_mode)
                                .unwrap_or_else(|| AgyModeOption::normalize_mode_id(pending_mode))
                        } else {
                            AgyModeOption::normalize_mode_id(pending_mode)
                        };
                        pending_norm.eq_ignore_ascii_case(&normalized)
                    });
                if cleared_pending {
                    self.pending_agy_mode_switch = None;
                }
                changed
                    || cleared_pending
                    || self.store.active_thread_id.as_deref() == Some(thread_id.as_str())
            }
            CoreEvent::AgyModesLoaded { modes } => {
                let modes_changed = self.store.apply_agy_modes_loaded(modes);
                let mode_reconciled = self.apply_new_session_default_mode_policy(HarnessKind::Agy, cx);
                modes_changed || mode_reconciled
            }
            CoreEvent::PromptSubmitted {
                thread,
                user_item,
                created_new_thread,
                origin,
            } => {
                self.mention_pinned_loaded_key = None;
                let target_thread_id = thread.id.clone();
                let target_workspace_id = thread.workspace_id.clone();
                let is_real_user_prompt = matches!(
                    &user_item.item,
                    TranscriptItem::UserMessage { content, .. }
                        if !is_watch_wake_prompt_text(content)
                );
                // Background origins (Delegation / WatchWake) MUST NEVER unlock the user's
                // submit guard or replace the user's optimistic placeholder thread.
                let optimistic_temp_id = self.submit_guard.on_prompt_submitted(
                    &origin,
                    &target_thread_id,
                    created_new_thread,
                );
                self.clear_submit_guard_timeout();

                let is_new_local_agy =
                    created_new_thread && origin.is_user() && thread.harness == HarnessKind::Agy;
                let is_new_local_codex =
                    created_new_thread && origin.is_user() && thread.harness == HarnessKind::Codex;
                if let Some(ref temp_id) = optimistic_temp_id {
                    self.turn_start_sweep.rekey(temp_id, &target_thread_id);
                    self.queued_messages.rekey_thread(temp_id, &target_thread_id);
                } else if origin.is_user() {
                    self.turn_start_sweep.trigger(
                        &target_thread_id,
                        std::time::Instant::now(),
                        cx.reduce_motion(),
                    );
                }
                if origin.is_user() {
                    self.cold_start_ignition.interrupt();
                }
                let outcome = if let Some(ref temp_id) = optimistic_temp_id {
                    self.store
                        .commit_optimistic_new_thread(temp_id, thread, user_item, &origin)
                } else {
                    self.store.apply_prompt_submitted(
                        thread,
                        user_item,
                        created_new_thread,
                        &origin,
                    )
                };
                if is_new_local_agy
                    && let Some(safe_mode) = self.store.take_safe_agy_new_thread_mode_pref()
                {
                    self.pending_agy_mode_switch =
                        Some((target_thread_id.clone(), safe_mode.clone()));
                    self.dispatch_core_command(UiCommand::SetAgySessionMode {
                        thread_id: target_thread_id.clone(),
                        mode_id: safe_mode,
                    });
                } else if is_new_local_codex {
                    let _ = self.store.take_codex_new_thread_permission_pref();
                }

                if origin.is_user() {
                    self.clear_watchdog_recovered_notice();
                    self.clear_contextual_error_if_scope_matches(&target_thread_id);
                    if created_new_thread {
                        let draft_scope = super::compose::contextual_error_scope_for(
                            None,
                            &target_workspace_id,
                        );
                        self.clear_contextual_error_if_scope_matches(&draft_scope);
                    }
                    let is_active_target = outcome.switched_active_thread
                        || self.store.active_thread_id.as_deref()
                            == Some(target_thread_id.as_str());
                    let is_queued_origin = super::compose::is_queued_submit_origin(&origin);
                    if outcome.switched_active_thread {
                        self.reset_transcript_for_thread_switch(None, window, cx);
                        crate::remember_active_thread_id(cx, self.store.active_thread_id.clone());
                    } else if is_active_target && let Some(idx) = outcome.appended_index {
                        if is_queued_origin {
                            let item_id = self
                                .store
                                .active_thread()
                                .and_then(|t| t.transcript.get(idx))
                                .map(|it| it.id().to_string());
                            self.transcript
                                .on_tail_item_appended_respecting_anchor(item_id.as_deref(), false);
                        } else {
                            self.transcript.on_user_message_appended(idx);
                        }
                    }
                    self.layout.set_sidebar_nav(self.store.nav_tab);
                    if !is_queued_origin && outcome.cleared_matching_draft {
                        self.confirmed_slash_commands
                            .remove(&Some(target_thread_id.clone()));
                    }
                    // Only clear composer when we did not already clear it during 0ms optimistic
                    // new-thread creation, and only when draft_version still matches (and never
                    // wipe live typing for an out-of-band queued dispatch receipt).
                    if !is_queued_origin
                        && optimistic_temp_id.is_none()
                        && outcome.cleared_matching_draft
                        && is_active_target
                    {
                        self.composer_textarea
                            .update(cx, |textarea, cx| textarea.set_value("", window, cx));
                    }
                    self.sync_composer_placeholder(window, cx);
                } else if self.store.active_thread_id.as_deref()
                    == Some(target_thread_id.as_str())
                    && let Some(idx) = outcome.appended_index
                {
                    // Background origin (Delegation / WatchWake): NEVER switch active thread,
                    // NEVER reset transcript, NEVER touch composer_textarea, and NEVER hijack
                    // a detached reader back to bottom (`005` / C1).
                    let item_id = self
                        .store
                        .active_thread()
                        .and_then(|t| t.transcript.get(idx))
                        .map(|it| it.id().to_string());
                    self.transcript
                        .on_tail_item_appended_respecting_anchor(item_id.as_deref(), false);
                }
                if is_real_user_prompt
                    && self.store.active_thread_id.as_deref() == Some(target_thread_id.as_str())
                {
                    self.request_thread_prompt_anchors(&target_thread_id);
                }
                true
            }
            CoreEvent::TurnStopped {
                updated_thread,
                notice_item,
                ..
            } => {
                let tid = updated_thread.id.clone();
                self.clear_stop_pending_for(&tid);
                if let Some((notice_idx, interrupted)) =
                    self.store.apply_turn_stopped(updated_thread, notice_item)
                    && self.store.active_thread_id.as_deref() == Some(tid.as_str())
                {
                    self.transcript.on_turn_stopped(notice_idx, &interrupted);
                }
                // WO-014 safety boundary: keep any queued messages after manual stop/cancel.
                self.sync_composer_placeholder(window, cx);
                true
            }
            CoreEvent::InteractionRequested {
                updated_thread,
                item,
            } => {
                let tid = updated_thread.id.clone();
                let is_active = self.store.active_thread_id.as_deref() == Some(tid.as_str());
                if let Some(res) = self.store.apply_interaction_requested(updated_thread, item)
                    && is_active
                {
                    self.transcript.apply_tail_stream_update(res);
                }
                self.on_session_tab_background_activated(
                    &crate::theme::local_thread_pref_key(&tid),
                    cx,
                );
                if is_active {
                    // R-005: dynamically provision & subscribe InputState for newly pushed question cards.
                    self.ensure_question_inputs_for_active_thread(window, cx);
                }
                true
            }
            CoreEvent::InteractionResolved {
                updated_thread,
                interaction_id,
                resolution,
            } => {
                let tid = updated_thread.id.clone();
                self.decision_receipt(
                    None,
                    Some(&updated_thread.workspace_id),
                    &tid,
                    &interaction_id,
                    Some(&resolution),
                );
                self.remove_question_inputs_for_card(&interaction_id);
                if let Some(row_idx) = self.store.apply_interaction_resolved(
                    updated_thread,
                    &interaction_id,
                    resolution,
                ) && self.store.active_thread_id.as_deref() == Some(tid.as_str())
                {
                    self.transcript.remeasure_item(row_idx);
                }
                true
            }
            CoreEvent::TurnChangesUpdated { thread_id, changes } => {
                let vw = f32::from(window.viewport_size().width);
                let is_remote_display = self.store.active_remote_thread.is_some();
                let is_active = !is_remote_display
                    && self.store.active_thread_id.as_deref() == Some(thread_id.as_str());
                let right_visible = self.layout.metrics(vw, 900.0).right_panel_visible;
                // E2: never auto-mark changes read merely on arrival; foreground post-paint gate
                // marks read only when Confirmed Changes is genuinely displayed with no overlay.
                self.right_files.panel.changes_revision =
                    self.right_files.panel.changes_revision.saturating_add(1);
                if self
                    .right_files
                    .panel
                    .presented_changes
                    .as_ref()
                    .is_some_and(|(tid, _)| tid == &thread_id)
                {
                    self.right_files.panel.presented_changes = None;
                }
                self.store
                    .apply_turn_changes_updated(&thread_id, changes, false);
                // Never steal an open right-panel tab when new changes arrive; only update the
                // initial collapsed default if the panel is hidden and unpinned.
                if is_active
                    && !right_visible
                    && !self.layout.right_panel_tab_user_selected
                    && self
                        .store
                        .active_display_thread()
                        .is_some_and(|t| !t.confirmed_file_changes().is_empty())
                {
                    let next = self
                        .layout
                        .apply_smart_default_right_panel_tab(true, false, true);
                    if self.right_panel_tab != next {
                        self.right_panel_tab = next;
                        self.inspector_page =
                            crate::right_panel::InspectorPage::from_core_tab(next);
                        self.pending_panel = false;
                    }
                }
                true
            }
            CoreEvent::TranscriptItemAppended { thread_id, item } => {
                let is_interaction = matches!(item.item, TranscriptItem::Interaction { .. });
                let affects_prompt_anchors = match &item.item {
                    TranscriptItem::UserMessage { content, .. } => {
                        !is_watch_wake_prompt_text(content)
                    }
                    TranscriptItem::AssistantMessage {
                        is_streaming: false,
                        ..
                    } => true,
                    _ => false,
                };
                let is_active = self.store.active_thread_id.as_deref() == Some(thread_id.as_str());
                let appended_msg_id = match &item.item {
                    TranscriptItem::UserMessage { id, .. }
                    | TranscriptItem::AssistantMessage { id, .. } => Some(id.clone()),
                    _ => None,
                };
                if let Some(thread) = self.store.threads.iter_mut().find(|t| t.id == thread_id) {
                    thread.total_transcript_items = thread.total_transcript_items.saturating_add(1);
                    if thread.transcript_loaded {
                        thread.transcript.push(item.item);
                        if is_active {
                            self.transcript.on_tail_item_appended_respecting_anchor(
                                appended_msg_id.as_deref(),
                                false,
                            );
                        }
                    }
                }
                if is_interaction && is_active {
                    self.ensure_question_inputs_for_active_thread(window, cx);
                }
                if is_active && affects_prompt_anchors {
                    self.request_thread_prompt_anchors(&thread_id);
                }
                true
            }
            CoreEvent::PayloadBlobStored { meta } => {
                if self.store.active_thread_id.as_deref() == Some(meta.thread_id.as_str()) {
                    self.store
                        .payload_blob_metas
                        .insert(meta.item_id.clone(), meta);
                }
                false
            }
            CoreEvent::ModelsLoaded { harness, models } => {
                self.model_sync.on_models_loaded(harness);
                if self.contextual_error.as_ref().is_some_and(|e| {
                    e.retry_kind == Some(crate::theme::ContextualRetryKind::RefreshModels(harness))
                }) {
                    self.contextual_error = None;
                }
                self.store.apply_models_loaded(harness, models);
                let prefs = crate::theme::current_ui_preferences(cx);
                let _ = super::reconcile_new_session_model_after_models_loaded(
                    &mut self.store,
                    &self.model_sync,
                    harness,
                    &prefs,
                );
                true
            }
            CoreEvent::ThinkingLevelsLoaded { harness, levels } => {
                self.store.apply_thinking_levels_loaded(harness, levels);
                let prefs = crate::theme::current_ui_preferences(cx);
                let _ = super::reconcile_new_session_thinking_after_levels_loaded(
                    &mut self.store,
                    &self.model_sync,
                    harness,
                    &prefs,
                );
                true
            }
            CoreEvent::MemoryTelemetryUpdated(telemetry) => {
                let prev = self.store.memory_readings.clone();
                self.store.apply_memory_telemetry(&telemetry);
                self.record_memory_telemetry_snapshot(telemetry);
                self.memory_reports_seen = self.memory_reports_seen.saturating_add(1);
                self.store.memory_readings != prev || self.runtime_monitor_open
            }
            CoreEvent::ProcessReclaimUpdated(report) => {
                self.store.apply_process_reclaim_updated(report);
                self.reclaim_reports_seen = self.reclaim_reports_seen.saturating_add(1);
                true
            }
            CoreEvent::AgyBackgroundStatusUpdated { thread_id, status } => {
                self.store
                    .apply_agy_background_status_updated(thread_id, status);
                true
            }
            CoreEvent::AgyPlanUpdated { thread_id, plan } => {
                self.store.apply_agy_plan_updated(thread_id, plan)
            }
            CoreEvent::AgyCommandsUpdated {
                workspace_id,
                thread_id,
                commands,
            } => {
                self.store
                    .apply_agy_commands_updated(workspace_id, thread_id, commands);
                true
            }
            CoreEvent::SlashTemplatesUpdated { templates } => {
                self.store.set_slash_templates(templates);
                true
            }
            CoreEvent::HarnessDefaultsUpdated { defaults } => {
                self.store.apply_harness_defaults_updated(defaults);
                false
            }
            CoreEvent::MentionPinnedMessagesLoaded { messages, .. } => {
                self.store.apply_mention_pinned_messages_loaded(messages);
                true
            }
            CoreEvent::DisconnectCheckPending {
                thread_id,
                native_session_id,
                prompt_text,
                expected_turn_id,
                reason,
            } => {
                self.store.set_disconnect_banner(
                    thread_id,
                    DisconnectBannerState::PendingCheck {
                        native_session_id,
                        prompt_text,
                        expected_turn_id,
                        reason,
                    },
                );
                true
            }
            CoreEvent::DisconnectRetryPrompt {
                thread_id,
                prompt_text,
                reason,
            } => {
                self.store.set_disconnect_banner(
                    thread_id,
                    DisconnectBannerState::RetryPrompt {
                        prompt_text,
                        reason,
                    },
                );
                true
            }
            CoreEvent::DisconnectRecoveryResolved { thread_id, .. } => {
                self.store.clear_disconnect_banner(&thread_id);
                true
            }
            CoreEvent::ThreadStateUpdated {
                thread_id,
                state,
                turn_metrics,
            } => {
                let prev_was_running = self
                    .store
                    .threads
                    .iter()
                    .find(|t| t.id == thread_id)
                    .is_some_and(super::compose::is_thread_running_for_queue);
                let was_user_stop = self.stop_pending_for.as_deref() == Some(thread_id.as_str());
                if !state.is_running() {
                    self.clear_stop_pending_for(&thread_id);
                }
                self.store
                    .apply_thread_state_updated(&thread_id, state.clone(), turn_metrics);
                if prev_was_running {
                    let key = crate::theme::local_thread_pref_key(&thread_id);
                    if state == ThreadRunState::Completed {
                        self.record_turn_finished_for_unread(
                            key,
                            crate::theme::TurnOutcome::Done,
                            cx,
                        );
                    } else if state == ThreadRunState::Idle && !was_user_stop {
                        self.record_turn_finished_for_unread(
                            key,
                            crate::theme::TurnOutcome::Failed,
                            cx,
                        );
                    }
                } else if state.is_running() {
                    self.on_session_tab_background_activated(
                        &crate::theme::local_thread_pref_key(&thread_id),
                        cx,
                    );
                }
                let has_queued = !self.queued_messages.is_empty_for(&thread_id);
                let is_archived = self.store.is_thread_archived(&thread_id);
                let has_pending_interactions = self
                    .store
                    .threads
                    .iter()
                    .find(|t| t.id == thread_id)
                    .is_some_and(|t| t.has_pending_interactions());
                let has_disconnect_banner = self.store.disconnect_banner_for(&thread_id).is_some();
                if super::compose::should_auto_dequeue_after_state_transition(
                    prev_was_running,
                    &state,
                    has_queued,
                    is_archived,
                    has_pending_interactions,
                    has_disconnect_banner,
                ) {
                    self.try_auto_dequeue_next_local(&thread_id, window, cx);
                } else {
                    self.sync_composer_placeholder(window, cx);
                }
                if state == ThreadRunState::Completed
                    && self.store.active_thread_id.as_deref() == Some(thread_id.as_str())
                {
                    self.request_thread_prompt_anchors(&thread_id);
                    if self.core_handle.is_some()
                        && self.store.active_remote_thread.is_none()
                        && self.store.bili_config().enabled
                        && !WorkbenchStore::is_optimistic_thread_id(&thread_id)
                    {
                        self.bili_panel.last_session_refresh =
                            Some((thread_id.clone(), std::time::Instant::now()));
                        self.dispatch_core_command(UiCommand::RefreshBiliSessionOffload {
                            thread_id: thread_id.clone(),
                        });
                    }
                }
                true
            }
            CoreEvent::TurnMetricsUpdated {
                thread_id,
                turn_metrics,
            } => {
                self.store
                    .apply_turn_metrics_updated(&thread_id, turn_metrics);
                true
            }
            CoreEvent::ThreadUsageUpdated { thread_id, usage } => {
                self.store.apply_thread_usage_updated(&thread_id, usage);
                true
            }
            CoreEvent::AgyQuotaUpdated {
                quota,
                refreshing,
                error,
            } => {
                self.store
                    .apply_agy_quota_updated(quota, refreshing, error);
                if !refreshing {
                    self.on_quota_snapshot_updated(cx);
                }
                true
            }
            CoreEvent::BiliServiceStatusUpdated(snapshot) => {
                self.store.apply_bili_service_status_updated(snapshot);
                true
            }
            CoreEvent::BiliSessionOffloadUpdated {
                thread_id,
                offload,
                refreshing,
                error,
            } => {
                self.store
                    .apply_bili_session_offload_updated(&thread_id, offload, refreshing, error);
                true
            }
            CoreEvent::BiliActionFeedback(feedback) => {
                let show_user_toast = matches!(
                    feedback.action,
                    workbench_core::model::BiliActionKind::StartService
                        | workbench_core::model::BiliActionKind::StopService
                        | workbench_core::model::BiliActionKind::RestartService
                        | workbench_core::model::BiliActionKind::TestEndpoint
                        | workbench_core::model::BiliActionKind::InstallPiPlugin
                );
                let toast_tone = if feedback.ok {
                    crate::theme::ToastTone::Success
                } else {
                    crate::theme::ToastTone::Error
                };
                let toast_msg = feedback.message.clone();
                self.store.apply_bili_action_feedback(feedback);
                if show_user_toast && !toast_msg.trim().is_empty() {
                    self.show_toast(toast_tone, toast_msg, cx);
                }
                true
            }
            CoreEvent::TranscriptItemUpserted { thread_id, item } => {
                let is_interaction = matches!(item.item, TranscriptItem::Interaction { .. });
                let affects_prompt_anchors = match &item.item {
                    TranscriptItem::UserMessage { content, .. } => {
                        !is_watch_wake_prompt_text(content)
                    }
                    TranscriptItem::AssistantMessage {
                        is_streaming: false,
                        ..
                    } => true,
                    _ => false,
                };
                let is_active = self.store.active_thread_id.as_deref() == Some(thread_id.as_str());
                if matches!(item.item, TranscriptItem::AssistantMessage { .. }) {
                    self.flush_pending_stream_deltas(true, cx);
                }
                let upserted_msg_id = match &item.item {
                    TranscriptItem::UserMessage { id, .. }
                    | TranscriptItem::AssistantMessage { id, .. } => Some(id.clone()),
                    _ => None,
                };
                let already_present = self
                    .store
                    .threads
                    .iter()
                    .find(|t| t.id == thread_id)
                    .is_some_and(|t| {
                        upserted_msg_id
                            .as_deref()
                            .is_some_and(|mid| t.transcript.iter().any(|it| it.id() == mid))
                    });
                if let Some(res) = self.store.apply_transcript_item_upserted(&thread_id, item)
                    && is_active
                {
                    if let Some(ref mid) = upserted_msg_id
                        && !already_present
                    {
                        self.transcript.record_detached_message_appended(mid);
                    } else {
                        self.transcript.record_detached_tail_changed(false);
                    }
                    self.transcript.apply_tail_stream_update(res);
                }
                if is_interaction && is_active {
                    self.ensure_question_inputs_for_active_thread(window, cx);
                }
                if is_active && affects_prompt_anchors {
                    self.request_thread_prompt_anchors(&thread_id);
                }
                true
            }
            CoreEvent::StreamTextDelta {
                thread_id,
                item_id,
                delta,
            } => self.enqueue_stream_delta_batched(&thread_id, &item_id, &delta, cx),
            CoreEvent::ReasoningDelta {
                thread_id,
                item_id,
                delta,
                is_summary,
            } => {
                if let Some(res) = self
                    .store
                    .apply_reasoning_delta(&thread_id, &item_id, &delta, is_summary)
                    && self.store.active_thread_id.as_deref() == Some(thread_id.as_str())
                {
                    self.transcript.apply_tail_stream_update(res);
                }
                true
            }
            CoreEvent::ToolOutputDelta {
                thread_id,
                item_id,
                delta,
            } => {
                if let Some(res) = self
                    .store
                    .apply_tool_output_delta(&thread_id, &item_id, &delta)
                    && self.store.active_thread_id.as_deref() == Some(thread_id.as_str())
                {
                    self.transcript.apply_tail_stream_update(res);
                }
                true
            }
            CoreEvent::ThreadReferenceExcerptReady(excerpt) => {
                self.apply_thread_reference_excerpt_ready(excerpt, window, cx)
            }
            CoreEvent::BackgroundHostModeChanged { enabled } => {
                self.lifecycle_mode_explicit = false;
                crate::clear_cli_lifecycle_override(cx);
                self.store.set_background_host_mode(enabled);
                crate::sync_app_background_host_mode(cx, enabled);
                true
            }
            CoreEvent::LocalHostIdentityLoaded(identity) => {
                self.store.set_local_host_identity(identity);
                true
            }
            CoreEvent::PairingCodeGenerated(issued) => {
                self.issued_pairing_code = Some(issued);
                self.peer_modal_feedback = Some(PeerModalFeedback::Success(
                    "已生成一次性配对码（10 分钟有效，单次消费防重放）".into(),
                ));
                self.ensure_peer_countdown_task(cx);
                true
            }
            CoreEvent::PeerPaired { peer, peers } => {
                let name = peer.display_name.clone();
                self.store.set_paired_peers(peers);
                self.pairing_code_input
                    .update(cx, |input, cx| input.set_value("", window, cx));
                self.peer_modal_feedback = Some(PeerModalFeedback::Success(format!(
                    "已配对远程主机「{name}」并固定 mTLS 证书指纹"
                )));
                true
            }
            CoreEvent::PairedPeersLoaded(peers) => {
                self.store.set_paired_peers(peers);
                self.reconcile_sidebar_host_filter();
                true
            }
            CoreEvent::PairedPeerRevocationUpdated {
                host_id,
                revoked,
                peers,
            } => {
                if revoked {
                    if self.remote_stream_batcher.matches_host(&host_id) {
                        self.clear_remote_stream_batch();
                    }
                    self.remote_sync.mark_finished(&host_id);
                    let prefix = format!("remote:{host_id}:");
                    let removed =
                        crate::theme::retain_session_tabs_preference(|k| !k.starts_with(&prefix), cx);
                    if removed > 0 {
                        self.show_toast(
                            crate::theme::ToastTone::Info,
                            format!("已移除 {removed} 个来自已吊销主机的标签"),
                            cx,
                        );
                    }
                }
                if revoked {
                    self.right_files.clear_remote_for_host(&host_id);
                }
                self.store.set_paired_peers(peers);
                self.peer_modal_feedback = Some(PeerModalFeedback::Success(if revoked {
                    format!("已吊销远程主机 {host_id} 的 mTLS 信任")
                } else {
                    format!("已恢复远程主机 {host_id} 的 mTLS 信任")
                }));
                true
            }
            CoreEvent::PairedPeerRemoved { host_id, peers } => {
                if self.remote_stream_batcher.matches_host(&host_id) {
                    self.clear_remote_stream_batch();
                }
                self.right_files.clear_remote_for_host(&host_id);
                let was_viewing = self
                    .store
                    .active_remote_thread
                    .as_ref()
                    .is_some_and(|v| v.host_id == host_id);
                self.remote_sync.mark_finished(&host_id);
                self.peer_host_groups.remove_remote_host(&host_id);
                self.queued_messages.clear_remote_host(&host_id);
                let prefix = format!("remote:{host_id}:");
                crate::theme::clear_unread_prefix_preference(&prefix, cx);
                let removed_tabs =
                    crate::theme::retain_session_tabs_preference(|k| !k.starts_with(&prefix), cx);
                if removed_tabs > 0 {
                    self.show_toast(
                        crate::theme::ToastTone::Info,
                        format!("已移除 {removed_tabs} 个来自已吊销主机的标签"),
                        cx,
                    );
                }
                self.last_turn_outcomes
                    .retain(|k, _| !k.starts_with(&prefix));
                if self
                    .manual_unread_hold
                    .as_deref()
                    .is_some_and(|k| k.starts_with(&prefix))
                {
                    self.manual_unread_hold = None;
                }
                self.store.apply_paired_peer_removed(&host_id, peers);
                self.reconcile_sidebar_host_filter();
                if was_viewing {
                    self.reset_transcript_for_thread_switch(None, window, cx);
                    self.sync_composer_from_store_draft(window, cx);
                }
                self.peer_modal_feedback = Some(PeerModalFeedback::Success(format!(
                    "已解除与远程主机 {host_id} 的配对并吊销信任"
                )));
                true
            }
            CoreEvent::ProjectWorktreePolicyUpdated { project, projects } => {
                self.store.workspaces = projects;
                self.store.upsert_workspace_project(project);
                true
            }
            CoreEvent::ThreadWorktreeUpdated {
                thread_id,
                worktree,
            } => {
                self.store.set_thread_worktree(thread_id, worktree);
                true
            }
            CoreEvent::SharedWorkspaceUpdated {
                workspace,
                workspaces,
            } => {
                self.store.set_shared_workspaces(workspaces);
                self.peer_modal_feedback = Some(PeerModalFeedback::Success(if workspace.enabled {
                    format!("已开放共享工作区白名单 ID：{}", workspace.shared_workspace_id)
                } else {
                    format!("已停用共享工作区白名单 ID：{}", workspace.shared_workspace_id)
                }));
                true
            }
            CoreEvent::SharedWorkspacesLoaded(workspaces) => {
                self.store.set_shared_workspaces(workspaces);
                true
            }
            CoreEvent::PeerServerStarted { listen_addr, .. } => {
                self.store.set_peer_server_listen_addr(Some(listen_addr));
                true
            }
            CoreEvent::PeerRelayConfigUpdated { relay_url } => {
                let text = relay_url.clone().unwrap_or_default();
                self.store.set_peer_relay_url(relay_url.clone());
                self.relay_url_input
                    .update(cx, |input, cx| input.set_value(text, window, cx));
                self.peer_modal_feedback = Some(PeerModalFeedback::Success(match relay_url {
                    Some(url) => format!("已保存 Relay 地址：{url}"),
                    None => "已关闭云端 Relay 穿透配置".to_string(),
                }));
                true
            }
            CoreEvent::PeerRelayStatusUpdated {
                relay_url,
                connected,
                message,
            } => {
                self.store
                    .set_peer_relay_status(relay_url, connected, Some(message));
                true
            }
            CoreEvent::PeerTransportUpdated { host_id, transport } => {
                self.store.set_peer_active_transport(&host_id, transport);
                true
            }
            CoreEvent::RemoteHostThreadsLoaded(page) => {
                self.remote_sync.mark_finished(&page.host_id);
                // T4 (WO-029): snapshot previous running states before overwriting remote threads.
                let prev_remote_states: std::collections::BTreeMap<
                    String,
                    (bool, Option<workbench_core::delegation::DelegationPhase>),
                > = self
                    .store
                    .remote_host_states
                    .get(&page.host_id)
                    .map(|hs| {
                        hs.threads
                            .iter()
                            .map(|t| {
                                let active_del = matches!(
                                    t.delegation_phase,
                                    Some(
                                        workbench_core::delegation::DelegationPhase::Registered
                                            | workbench_core::delegation::DelegationPhase::Dispatching
                                            | workbench_core::delegation::DelegationPhase::Accepted
                                    )
                                );
                                (
                                    t.thread_id.clone(),
                                    (t.state.is_running() || active_del, t.delegation_phase),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let incoming_transitions: Vec<(String, crate::theme::TurnOutcome)> = page
                    .threads
                    .iter()
                    .filter_map(|t| {
                        let (prev_running, prev_phase) = prev_remote_states
                            .get(&t.thread_id)
                            .copied()
                            .unwrap_or((false, None));
                        let key =
                            crate::theme::remote_thread_pref_key(&page.host_id, &t.thread_id);
                        if t.delegation_phase
                            == Some(workbench_core::delegation::DelegationPhase::Failed)
                            && prev_phase
                                != Some(workbench_core::delegation::DelegationPhase::Failed)
                        {
                            Some((key, crate::theme::TurnOutcome::Failed))
                        } else if prev_running {
                            if t.state == ThreadRunState::Completed
                                || t.delegation_phase
                                    == Some(workbench_core::delegation::DelegationPhase::Succeeded)
                            {
                                Some((key, crate::theme::TurnOutcome::Done))
                            } else if t.state == ThreadRunState::Idle {
                                Some((key, crate::theme::TurnOutcome::Failed))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    })
                    .collect();
                let incoming_bg_activations: Vec<String> = page
                    .threads
                    .iter()
                    .filter_map(|t| {
                        let (prev_running, _) = prev_remote_states
                            .get(&t.thread_id)
                            .copied()
                            .unwrap_or((false, None));
                        let now_active = t.state.is_running()
                            || t.pending_interaction_count > 0
                            || t.state == ThreadRunState::NeedsAttention;
                        (!prev_running && now_active)
                            .then(|| crate::theme::remote_thread_pref_key(&page.host_id, &t.thread_id))
                    })
                    .collect();
                // B3: Verify scope before recording last_success_at so stale queries never
                // overwrite host freshness or cross-pollute another host.
                let query_matches = page
                    .search
                    .trim()
                    .eq_ignore_ascii_case(self.store.filter.search_query.trim());
                if query_matches {
                    let secs = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs());
                    let mins = (secs / 60) % (24 * 60);
                    let hh = (mins / 60) % 24;
                    let mm = mins % 60;
                    self.peer_host_groups
                        .record_host_success(&page.host_id, format!("{hh:02}:{mm:02}"));
                }
                self.store.apply_remote_host_threads_loaded(page);
                for (key, outcome) in incoming_transitions {
                    self.record_turn_finished_for_unread(key, outcome, cx);
                }
                for key in incoming_bg_activations {
                    self.on_session_tab_background_activated(&key, cx);
                }
                true
            }
            CoreEvent::RemoteHostPendingInteractionsSynced {
                host_id,
                is_append,
                pending_interactions,
            } => {
                self.store.apply_remote_host_pending_interactions_synced(
                    &host_id,
                    is_append,
                    pending_interactions,
                );
                true
            }
            CoreEvent::RemoteThreadOpened {
                host_id,
                thread,
                snapshot,
                pending_interactions,
                subscription_id,
            } => {
                self.cold_start_ignition.interrupt();
                self.clear_remote_stream_batch();
                let opened_tid = thread.thread_id.clone();
                let opened_sw_id = thread.shared_workspace_id.clone();
                if let Some(created_draft_key) = self
                    .submit_guard
                    .on_remote_thread_opened(&host_id, &opened_sw_id)
                {
                    self.clear_submit_guard_timeout();
                    let create_scope =
                        super::compose::remote_new_contextual_error_scope(&host_id, &opened_sw_id);
                    self.clear_contextual_error_if_scope_matches(&create_scope);
                    let ver = self.store.draft_version_for(Some(&created_draft_key));
                    let _ = self
                        .store
                        .clear_draft_if_version_matches(Some(&created_draft_key), ver);
                    self.confirmed_slash_commands
                        .remove(&Some(created_draft_key));
                }
                let focus_id = self
                    .pending_remote_focus_interaction
                    .take()
                    .and_then(|(h, t, iid)| (h == host_id && t == opened_tid).then_some(iid));
                let matched_pending_jump = self
                    .pending_library_asset_jump
                    .take()
                    .filter(|p| p.matches_remote(&host_id, &opened_tid));
                let should_reveal_jump = matched_pending_jump.as_ref().is_some_and(|p| {
                    p.item_id.as_deref().is_some_and(|expected_iid| {
                        self.store.active_search_jump.as_ref().is_some_and(|j| {
                            j.thread_id == opened_tid && j.item_id == expected_iid
                        })
                    })
                });
                let opened_key = crate::theme::remote_thread_pref_key(&host_id, &opened_tid);
                let host_for_caps = host_id.clone();
                self.store.apply_remote_thread_opened_with_pending(
                    host_id,
                    thread,
                    snapshot,
                    pending_interactions,
                    subscription_id,
                );
                if self.core_handle.is_some()
                    && self
                        .store
                        .remote_capabilities_for(&host_for_caps, Some(&opened_sw_id))
                        .is_none()
                {
                    self.dispatch_core_command(UiCommand::LoadRemoteCapabilities {
                        host_id: host_for_caps,
                        shared_workspace_id: Some(opened_sw_id),
                    });
                }
                self.right_files.panel.remote_changes_denied = None;
                self.request_remote_thread_changes_if_eligible();
                self.mark_thread_viewed_on_switch(&opened_key, cx);
                self.on_session_tab_opened_key(&opened_key, cx);
                self.composer_menu = None;
                self.store.focused_interaction_id = focus_id.clone();
                if !should_reveal_jump {
                    self.store.set_active_search_jump(None);
                }
                self.question_inputs.clear();
                self.question_textareas.clear();
                self.reset_transcript_for_thread_switch(focus_id.as_deref(), window, cx);
                if should_reveal_jump {
                    let _ = self.reveal_active_search_jump_target(cx);
                }
                self.ensure_question_inputs_for_active_thread(window, cx);
                self.sync_composer_from_store_draft(window, cx);
                true
            }
            CoreEvent::RemoteThreadUpdated {
                host_id,
                thread_id,
                update,
                ..
            } => {
                // Route streaming text/reasoning/tool deltas through the independent 16 ms
                // remote `StreamDeltaBatcher` (`WO-119B`) so rendering stays 60 Hz smooth and
                // uses `text_views.push_stream_delta` + single-row remeasure.
                let delta_route = match &update {
                    RemoteThreadViewUpdate::StreamTextDelta { item_id, delta } => Some((
                        item_id.as_str(),
                        super::transcript::RemoteStreamDeltaKind::AssistantText,
                        delta.as_str(),
                    )),
                    RemoteThreadViewUpdate::ReasoningDelta {
                        item_id,
                        delta,
                        is_summary,
                    } => Some((
                        item_id.as_str(),
                        if *is_summary {
                            super::transcript::RemoteStreamDeltaKind::ReasoningSummary
                        } else {
                            super::transcript::RemoteStreamDeltaKind::ReasoningDetail
                        },
                        delta.as_str(),
                    )),
                    RemoteThreadViewUpdate::ToolOutputDelta { item_id, delta } => Some((
                        item_id.as_str(),
                        super::transcript::RemoteStreamDeltaKind::ToolOutput,
                        delta.as_str(),
                    )),
                    _ => None,
                };
                if let Some((item_id, kind, delta)) = delta_route {
                    self.enqueue_remote_stream_delta(&host_id, &thread_id, item_id, kind, delta, cx)
                } else {
                    // Causal barrier: flush pending remote deltas before applying structural or
                    // control updates (Append/Upsert/Status/Interaction/Title/Metrics).
                    let _ = self.flush_remote_stream_batch(true, cx);
                    let prev_remote_running = self
                        .store
                        .active_remote_thread
                        .as_ref()
                        .filter(|r| r.host_id == host_id && r.summary.thread_id == thread_id)
                        .is_some_and(|r| r.summary.state.is_running());
                    let next_remote_state = match &update {
                        RemoteThreadViewUpdate::ThreadStateUpdated { state, .. } => {
                            Some(state.clone())
                        }
                        _ => None,
                    };
                    if let RemoteThreadViewUpdate::InteractionResolved { interaction_id, .. } =
                        &update
                    {
                        self.remove_question_inputs_for_card(interaction_id);
                    }
                    let needs_question_inputs = matches!(
                        update,
                        RemoteThreadViewUpdate::InteractionRequested { .. }
                            | RemoteThreadViewUpdate::TranscriptItemAppended { .. }
                            | RemoteThreadViewUpdate::TranscriptItemUpserted { .. }
                    );
                    if let Some(res) =
                        self.store
                            .apply_remote_thread_updated(&host_id, &thread_id, &update)
                    {
                        let is_new_append = matches!(
                            res,
                            workbench_core::model::StreamApplyResult::AppendedNew { .. }
                        );
                        match &update {
                            RemoteThreadViewUpdate::TranscriptItemAppended { item }
                            | RemoteThreadViewUpdate::TranscriptItemUpserted { item } => {
                                if is_new_append
                                    && matches!(
                                        item.item,
                                        TranscriptItem::UserMessage { .. }
                                            | TranscriptItem::AssistantMessage { .. }
                                    )
                                {
                                    self.transcript
                                        .record_detached_message_appended(item.item.id());
                                } else {
                                    self.transcript.record_detached_tail_changed(false);
                                }
                            }
                            _ => {}
                        }
                        self.transcript.apply_tail_stream_update(res);
                        if let Some(display_thread) = self.store.active_display_thread() {
                            self.transcript.sync_with_thread(display_thread);
                        }
                    }
                    if needs_question_inputs {
                        self.ensure_question_inputs_for_active_thread(window, cx);
                    }
                    if let Some(state) = next_remote_state {
                        let remote_key = WorkbenchStore::remote_draft_key(&host_id, &thread_id);
                        if !state.is_running() {
                            self.clear_stop_pending_for(&remote_key);
                        }
                        if prev_remote_running {
                            let pref_key =
                                crate::theme::remote_thread_pref_key(&host_id, &thread_id);
                            if state == ThreadRunState::Completed {
                                self.record_turn_finished_for_unread(
                                    pref_key,
                                    crate::theme::TurnOutcome::Done,
                                    cx,
                                );
                            } else if state == ThreadRunState::Idle {
                                self.record_turn_finished_for_unread(
                                    pref_key,
                                    crate::theme::TurnOutcome::Failed,
                                    cx,
                                );
                            }
                        }
                        let has_queued = !self.queued_messages.is_empty_for(&remote_key);
                        let has_pending = self
                            .store
                            .active_remote_thread
                            .as_ref()
                            .filter(|r| r.host_id == host_id && r.summary.thread_id == thread_id)
                            .is_some_and(|r| r.thread.has_pending_interactions());
                        if super::compose::should_auto_dequeue_after_state_transition(
                            prev_remote_running,
                            &state,
                            has_queued,
                            false,
                            has_pending,
                            false,
                        ) {
                            self.try_auto_dequeue_next_remote(&host_id, &thread_id, window, cx);
                        } else {
                            self.sync_composer_placeholder(window, cx);
                        }
                    }
                    true
                }
            }
            CoreEvent::RemoteThreadResynced {
                host_id,
                thread_id,
                items,
                thread,
                pending_interactions,
                reason,
                ..
            } => {
                let _ = self.flush_remote_stream_batch(true, cx);
                let remote_key = WorkbenchStore::remote_draft_key(&host_id, &thread_id);
                let is_older_page = matches!(
                    reason,
                    workbench_core::peer::RemoteResyncReason::OlderHistoryPage { .. }
                );
                let is_newer_page = matches!(
                    reason,
                    workbench_core::peer::RemoteResyncReason::NewerHistoryPage { .. }
                );
                let saved_older_anchor = if self
                    .pending_history_anchor
                    .as_ref()
                    .is_some_and(|(pending_tid, _)| pending_tid == &remote_key)
                {
                    self.pending_history_anchor
                        .take()
                        .and_then(|(_, anchor)| anchor)
                } else {
                    None
                };
                if is_newer_page
                    && self.pending_newer_history_thread.as_deref() == Some(remote_key.as_str())
                {
                    self.pending_newer_history_thread = None;
                }
                let is_active_same = self
                    .store
                    .active_remote_thread
                    .as_ref()
                    .is_some_and(|r| r.host_id == host_id && r.summary.thread_id == thread_id);
                let preserve_anchor = is_active_same
                    && (is_older_page || is_newer_page || self.transcript.show_jump_to_bottom());
                let anchor_before = if preserve_anchor {
                    saved_older_anchor.or_else(|| {
                        self.store
                            .active_display_thread()
                            .and_then(|t| self.transcript.top_anchor_snapshot(t))
                    })
                } else {
                    None
                };
                if self.store.apply_remote_thread_resynced_with_meta(
                    &host_id,
                    &thread_id,
                    items,
                    thread,
                    Some(pending_interactions),
                    reason,
                ) {
                    if preserve_anchor {
                        if let Some(display_thread) = self.store.active_display_thread() {
                            self.transcript.sync_with_thread(display_thread);
                            self.transcript
                                .restore_top_anchor_snapshot(display_thread, anchor_before);
                        }
                        if !is_older_page && !is_newer_page {
                            self.transcript.record_detached_tail_changed(true);
                        }
                    } else {
                        let focused_id = self.store.focused_interaction_id.clone();
                        self.reset_transcript_for_thread_switch(focused_id.as_deref(), window, cx);
                    }
                    self.ensure_question_inputs_for_active_thread(window, cx);
                }
                true
            }
            CoreEvent::RemoteThreadClosed { host_id, thread_id } => {
                let remote_key = WorkbenchStore::remote_draft_key(&host_id, &thread_id);
                self.clear_stop_pending_for(&remote_key);
                if self
                    .pending_history_anchor
                    .as_ref()
                    .is_some_and(|(k, _)| k == &remote_key)
                {
                    self.pending_history_anchor = None;
                }
                if self.pending_newer_history_thread.as_deref() == Some(remote_key.as_str()) {
                    self.pending_newer_history_thread = None;
                }
                if self.remote_stream_batcher.matches_scope(&host_id, &thread_id) {
                    self.clear_remote_stream_batch();
                }
                // Only clear `pending_library_asset_jump` when the closed remote thread matches it;
                // switching Remote A -> Remote B closes A first and must preserve B's pending jump.
                let had_pending = self.pending_library_asset_jump.is_some();
                let preserved_pending = self
                    .pending_library_asset_jump
                    .take()
                    .filter(|p| !p.matches_remote(&host_id, &thread_id));
                let closed_matched_pending = had_pending && preserved_pending.is_none();
                if self.store.apply_remote_thread_closed(&host_id, &thread_id) {
                    self.reset_transcript_for_thread_switch(None, window, cx);
                    self.sync_composer_from_store_draft(window, cx);
                }
                self.pending_library_asset_jump = preserved_pending;
                if closed_matched_pending
                    && self
                        .store
                        .active_search_jump
                        .as_ref()
                        .is_some_and(|j| j.thread_id == thread_id)
                {
                    self.store.set_active_search_jump(None);
                }
                true
            }
            CoreEvent::RemoteInteractionResolved {
                host_id,
                thread_id,
                interaction_id,
                resolution,
                state,
                pending_interactions,
                resolved,
                already_resolved,
            } => {
                self.decision_receipt(
                    Some(&host_id),
                    None,
                    &thread_id,
                    &interaction_id,
                    resolution
                        .as_ref()
                        .filter(|_| resolved && !already_resolved),
                );
                self.remove_question_inputs_for_card(&interaction_id);
                if let Some(row_idx) = self.store.apply_remote_interaction_resolved(
                    &host_id,
                    &thread_id,
                    &interaction_id,
                    resolution,
                    state,
                    pending_interactions,
                ) {
                    if let Some(display_thread) = self.store.active_display_thread() {
                        self.transcript
                            .remeasure_transcript_item_in_thread(display_thread, row_idx);
                    } else {
                        self.transcript.remeasure_item(row_idx);
                    }
                }
                true
            }
            CoreEvent::RemotePromptSubmitted {
                host_id,
                thread_id,
                draft_key,
                draft_version,
            } => {
                self.submit_guard
                    .on_remote_prompt_submitted(&host_id, &thread_id, &draft_key);
                self.clear_submit_guard_timeout();
                let is_queued_origin =
                    draft_key.starts_with(super::compose::QUEUED_SUBMIT_ORIGIN_PREFIX);
                if !is_queued_origin {
                    let remote_scope =
                        super::compose::remote_contextual_error_scope(&host_id, &thread_id);
                    self.clear_contextual_error_if_scope_matches(&remote_scope);
                    let cleared = self
                        .store
                        .clear_draft_if_version_matches(Some(&draft_key), draft_version);
                    if cleared {
                        self.confirmed_slash_commands
                            .remove(&Some(draft_key.clone()));
                    }
                    let active_key = self.store.active_composer_draft_key();
                    if cleared
                        && active_key.as_deref() == Some(draft_key.as_str())
                        && !self.composer_textarea.read(cx).is_composing()
                    {
                        self.composer_textarea
                            .update(cx, |textarea, cx| textarea.set_value("", window, cx));
                    }
                }
                self.sync_composer_placeholder(window, cx);
                true
            }
            CoreEvent::RemoteThreadStopped { host_id, thread_id } => {
                let remote_key = WorkbenchStore::remote_draft_key(&host_id, &thread_id);
                let still_running = self
                    .store
                    .active_remote_thread
                    .as_ref()
                    .filter(|r| r.host_id == host_id && r.summary.thread_id == thread_id)
                    .is_some_and(|r| r.summary.state.is_running());
                if !still_running {
                    self.clear_stop_pending_for(&remote_key);
                }
                true
            }
            CoreEvent::RemoteCapabilitiesLoaded(caps) => {
                let host_id = caps.host_id.clone();
                let sw_opt = caps.shared_workspace_id.clone();
                let allow_files = caps.capabilities.allow_read_files;
                self.store.apply_remote_capabilities_loaded(caps);
                let matches_active_remote_files = self
                    .right_files
                    .remote_files
                    .scope
                    .as_ref()
                    .is_some_and(|(h, sw)| {
                        h == &host_id
                            && sw_opt
                                .as_deref()
                                .is_none_or(|csw| csw.is_empty() || csw == sw)
                    });
                if matches_active_remote_files {
                    if !allow_files {
                        self.right_files.remote_files.permission_denied = true;
                        self.right_files.remote_files.dir_error =
                            Some(crate::right_panel::files::REMOTE_FILES_PERMISSION_DENIED_MESSAGE.to_string());
                        self.right_files.remote_files.loaded_dirs.clear();
                        self.right_files.clear_remote_preview();
                    } else if self.inspector_page == crate::right_panel::InspectorPage::Library {
                        self.ensure_remote_files_root_loaded(cx);
                    }
                }
                true
            }
            CoreEvent::RemoteThreadConfigUpdated {
                host_id,
                thread_id,
                model_id,
                thinking_level,
            } => {
                self.store.apply_remote_thread_config_updated(
                    &host_id,
                    &thread_id,
                    model_id,
                    thinking_level,
                );
                true
            }
            CoreEvent::RemoteWorkspaceDirLoaded {
                host_id,
                shared_workspace_id,
                relative_path,
                entries,
            } => self.right_files.remote_files.apply_dir_loaded(
                &host_id,
                &shared_workspace_id,
                relative_path,
                entries,
            ),
            CoreEvent::RemoteWorkspaceFileLoaded {
                host_id,
                shared_workspace_id,
                relative_path,
                content,
                total_bytes,
                truncated,
                is_binary,
            } => self.right_files.apply_remote_file_preview(
                &host_id,
                &shared_workspace_id,
                relative_path,
                content,
                total_bytes,
                truncated,
                is_binary,
                cx,
            ),
            CoreEvent::RemoteThreadChangesLoaded {
                host_id,
                thread_id,
                changes,
            } => {
                if self
                    .right_files
                    .panel
                    .remote_changes_denied
                    .as_ref()
                    .is_some_and(|(h, t)| h == &host_id && t == &thread_id)
                {
                    self.right_files.panel.remote_changes_denied = None;
                }
                let applied = self
                    .store
                    .apply_remote_thread_changes_loaded(&host_id, &thread_id, changes);
                if applied {
                    self.right_files.panel.changes_revision =
                        self.right_files.panel.changes_revision.saturating_add(1);
                }
                applied
            }
            CoreEvent::RemoteDelegationsReconciled { .. } => true,
            CoreEvent::ThreadForked {
                thread,
                fork_info,
                excerpt_draft_text,
                worktree,
            } => {
                let fork_toast = super::finish_fork_success(&mut self.forking_in_progress);
                self.cold_start_ignition.interrupt();
                self.store
                    .apply_thread_forked(thread, fork_info, excerpt_draft_text, worktree);
                self.last_core_error = None;
                self.mention_pinned_loaded_key = None;
                self.question_inputs.clear();
                self.question_textareas.clear();
                self.reset_transcript_for_thread_switch(None, window, cx);
                self.ensure_question_inputs_for_active_thread(window, cx);
                self.sync_composer_from_store_draft(window, cx);
                self.sync_right_files_workspace_state(cx);
                crate::remember_active_thread_id(cx, self.store.active_thread_id.clone());
                self.composer_textarea
                    .update(cx, |textarea, cx| textarea.focus(window, cx));
                self.show_toast(crate::theme::ToastTone::Success, fork_toast, cx);
                true
            }
            CoreEvent::ThreadDescendantCount {
                thread_id,
                active_descendant_count,
            } => {
                if self
                    .pending_archive_confirm
                    .as_ref()
                    .is_some_and(|(pending_tid, _)| pending_tid == &thread_id)
                {
                    if let Some((tid, title)) = self.pending_archive_confirm.take() {
                        self.archive_thread_confirm =
                            Some(crate::sidebar::ArchiveThreadConfirmState {
                                thread_id: tid,
                                title,
                                descendant_count: active_descendant_count,
                            });
                        return true;
                    }
                } else if let Some(ref mut confirm) = self.archive_thread_confirm
                    && confirm.thread_id == thread_id
                {
                    confirm.descendant_count = active_descendant_count;
                    return true;
                }
                false
            }
            CoreEvent::ThreadArchived {
                root_thread_id,
                archived_thread_ids,
                archived_threads,
                native_archive_synced_count: _,
            } => {
                let root_title = archived_threads
                    .iter()
                    .find(|r| r.thread.id == root_thread_id)
                    .map(|r| r.thread.title.clone())
                    .or_else(|| {
                        self.store
                            .threads
                            .iter()
                            .find(|t| t.id == root_thread_id)
                            .map(|t| t.title.clone())
                    })
                    .unwrap_or_else(|| "会话".to_string());
                let child_count = archived_thread_ids.len().saturating_sub(1);
                self.queued_messages.clear_threads(&archived_thread_ids);
                let archived_keys: Vec<String> = archived_thread_ids
                    .iter()
                    .map(|id| crate::theme::local_thread_pref_key(id))
                    .collect();
                if let Some(ref held) = self.manual_unread_hold
                    && archived_keys.iter().any(|k| k == held)
                {
                    self.manual_unread_hold = None;
                }
                for key in &archived_keys {
                    self.last_turn_outcomes.remove(key);
                }
                crate::theme::clear_threads_unread_preference(&archived_keys, cx);
                crate::theme::retain_session_tabs_preference(
                    |k| !archived_keys.iter().any(|ak| ak == k),
                    cx,
                );
                self.sync_session_tabs_to_store(cx);
                let active_changed = self
                    .store
                    .apply_threads_archived(&archived_thread_ids, archived_threads);
                self.mention_pinned_loaded_key = None;
                if active_changed {
                    self.pending_history_anchor = None;
                    self.question_inputs.clear();
                    self.question_textareas.clear();
                    self.reset_transcript_for_thread_switch(None, window, cx);
                    if let Some(next_id) = self.store.active_thread_id.clone() {
                        if self.core_handle.is_some()
                            && !WorkbenchStore::is_optimistic_thread_id(&next_id)
                        {
                            self.dispatch_core_command(UiCommand::SelectThread {
                                thread_id: next_id,
                                tail_limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
                            });
                        } else {
                            self.ensure_question_inputs_for_active_thread(window, cx);
                        }
                    } else if self.is_new_session_draft() {
                        let active_ws = self.store.active_workspace_id.clone();
                        let harness = self.resolved_default_harness_for(&active_ws, cx);
                        self.enter_new_session_harness(harness, true, cx);
                    }
                    self.sync_composer_from_store_draft(window, cx);
                    self.sync_right_files_workspace_state(cx);
                    crate::remember_active_thread_id(cx, self.store.active_thread_id.clone());
                }
                let toast_msg = if child_count > 0 {
                    format!("已归档「{root_title}」（含 {child_count} 个子会话）")
                } else {
                    format!("已归档「{root_title}」")
                };
                self.show_toast(crate::theme::ToastTone::Success, toast_msg, cx);
                true
            }
            CoreEvent::ThreadUnarchived {
                root_thread_id: _,
                restored_threads,
                archived_threads,
            } => {
                self.store
                    .apply_threads_unarchived(restored_threads, archived_threads);
                self.mention_pinned_loaded_key = None;
                true
            }
            CoreEvent::ArchivedThreadsLoaded(archived_threads) => {
                self.store.apply_archived_threads_loaded(archived_threads);
                true
            }
            CoreEvent::ArchivedThreadsPurged {
                deleted_count,
                archived_threads,
            } => {
                self.store.apply_archived_threads_loaded(archived_threads);
                if deleted_count > 0 {
                    self.show_toast(
                        crate::theme::ToastTone::Success,
                        format!("已彻底删除 {deleted_count} 条已归档会话"),
                        cx,
                    );
                }
                true
            }
            CoreEvent::LocalSessionsScanned(summary) => {
                self.import_sessions.apply_scan_summary(summary);
                true
            }
            CoreEvent::LocalSessionsImported(outcome) => {
                let first_imported_tid = outcome.imported_threads.first().map(|t| t.id.clone());
                let origin_tid = self.import_sessions.import_origin_thread_id.take();
                let user_stayed_on_origin = self.store.active_thread_id == origin_tid;
                self.import_sessions.apply_import_outcome(&outcome);
                self.store.apply_local_sessions_imported(
                    outcome.workspaces.clone(),
                    outcome.imported_threads.clone(),
                );
                self.mention_pinned_loaded_key = None;
                self.sync_right_files_workspace_state(cx);
                if outcome.imported_count > 0 && self.core_handle.is_some() {
                    // Refresh the sidebar's own SQLite search/pagination view without disturbing Ctrl+K palette.
                    self.dispatch_search_now(0);
                }

                let (tone, msg) = if outcome.imported_count > 0 && outcome.failed_count == 0 {
                    if outcome.skipped_duplicate_count > 0 {
                        (
                            crate::theme::ToastTone::Success,
                            format!(
                                "已导入 {} 个本地会话，跳过 {} 个已存在会话",
                                outcome.imported_count, outcome.skipped_duplicate_count
                            ),
                        )
                    } else {
                        (
                            crate::theme::ToastTone::Success,
                            format!("已成功导入 {} 个本地会话", outcome.imported_count),
                        )
                    }
                } else if outcome.imported_count > 0 {
                    (
                        crate::theme::ToastTone::Info,
                        format!(
                            "已导入 {} 个会话，{} 个失败，{} 个已存在跳过",
                            outcome.imported_count,
                            outcome.failed_count,
                            outcome.skipped_duplicate_count
                        ),
                    )
                } else if outcome.failed_count > 0 {
                    (
                        crate::theme::ToastTone::Error,
                        format!("导入失败（{} 个会话未能导入）", outcome.failed_count),
                    )
                } else {
                    (
                        crate::theme::ToastTone::Info,
                        format!(
                            "所选 {} 个会话均已导入，未重复创建",
                            outcome.skipped_duplicate_count
                        ),
                    )
                };
                self.show_toast(tone, msg, cx);

                if outcome.failed_count == 0
                    && outcome.imported_count > 0
                    && user_stayed_on_origin
                {
                    self.close_import_sessions_modal(false, window, cx);
                    if let Some(tid) = first_imported_tid {
                        self.select_thread(tid, None, window, cx);
                    }
                }
                true
            }
            CoreEvent::CodexConfigWarning { message } => {
                if let Some(toast_msg) = super::record_codex_config_warning_toast(
                    &mut self.seen_codex_config_warnings,
                    &message,
                ) {
                    self.show_toast(crate::theme::ToastTone::Info, toast_msg, cx);
                    true
                } else {
                    false
                }
            }
            CoreEvent::CodexRateLimitsUpdated(snapshot) => {
                self.codex_rate_limits = snapshot;
                self.on_quota_snapshot_updated(cx);
                true
            }
            CoreEvent::Error { operation, message } => {
                if let Some(fork_err_toast) =
                    super::finish_fork_error(&mut self.forking_in_progress, &operation, &message)
                {
                    self.show_toast(crate::theme::ToastTone::Error, fork_err_toast, cx);
                }
                let state = &mut self.right_files.panel;
                if operation == "LoadOlderTranscriptPage" {
                    for id in std::mem::take(&mut state.fetching) {
                        state.older.remove(&id);
                        state.pages.entry(id).or_default();
                    }
                }
                if state.submitting.as_ref().is_some_and(|key| {
                    if key.remote {
                        operation
                            == format!("ResolveRemoteInteraction({}/{})", key.host, key.thread)
                    } else {
                        operation == "ResolveApproval"
                    }
                }) {
                    state.submitting = None;
                    self.show_toast(crate::theme::ToastTone::Error, message.clone(), cx);
                }
                let submit_error_match = self.submit_guard.on_core_error_with_scope(&operation);
                let submit_error_scope = submit_error_match.as_ref().map(|m| m.origin_scope.clone());
                if let Some(payload) = submit_error_match.and_then(|m| m.rollback) {
                    self.rollback_optimistic_new_thread_ui(payload, window, cx);
                }
                self.clear_submit_guard_timeout();
                if let Some(host_id) = extract_remote_error_host_id(&operation) {
                    if self.remote_stream_batcher.matches_host(&host_id) {
                        self.clear_remote_stream_batch();
                    }
                    self.remote_sync.mark_finished(&host_id);
                    self.store.mark_remote_host_offline(&host_id, message.clone());
                }
                if matches!(
                    operation.as_str(),
                    "GeneratePairingCode"
                        | "ConsumePairingCode"
                        | "SetPairedPeerRevoked"
                        | "RemovePairedPeer"
                        | "SetSharedWorkspaceEnabled"
                ) {
                    self.peer_modal_feedback = Some(PeerModalFeedback::Error(message.clone()));
                }
                if matches!(
                    operation.as_str(),
                    "SetAgySessionMode" | "SetThreadPermissionMode"
                ) {
                    self.pending_agy_mode_switch = None;
                }
                if operation == "RefreshModels" {
                    let failed_harness = super::infer_refresh_models_error_harness(&message);
                    self.model_sync.on_refresh_models_error(failed_harness);
                    if let Some(h) = failed_harness {
                        self.contextual_error = Some(crate::theme::ContextualError {
                            scope: self.current_contextual_error_scope(),
                            operation: operation.clone(),
                            message: message.clone(),
                            preserved_note: Some("草稿与当前配置已保留".into()),
                            retry_kind: Some(crate::theme::ContextualRetryKind::RefreshModels(h)),
                        });
                    }
                }
                if operation == "CountThreadDescendants" {
                    self.pending_archive_confirm = None;
                }
                if operation == "EditAndRerunAgyMessage" {
                    self.editing_user_message_submitting = false;
                    self.show_toast(crate::theme::ToastTone::Error, message.clone(), cx);
                }
                if operation == "StopTurn" || operation.starts_with("StopRemoteThread(") {
                    self.stop_pending_for = None;
                    self.stop_pending_timeout_task = None;
                    if operation.starts_with("StopRemoteThread(") {
                        self.show_toast(
                            crate::theme::ToastTone::Error,
                            format!("停止远端会话失败：{message}"),
                            cx,
                        );
                    }
                }
                if operation.starts_with("UpdateRemoteThreadConfig(") {
                    self.show_toast(
                        crate::theme::ToastTone::Error,
                        format!("切换远端配置失败：{message}"),
                        cx,
                    );
                }
                if operation.starts_with("LoadRemoteTranscriptPage(") {
                    self.pending_history_anchor = None;
                    self.pending_newer_history_thread = None;
                    self.show_toast(
                        crate::theme::ToastTone::Error,
                        format!("加载远端历史失败：{message}"),
                        cx,
                    );
                }
                if let Some((host_id, sw_id)) =
                    parse_remote_op_pair(&operation, "LoadRemoteWorkspaceDir(")
                {
                    let _ = self
                        .right_files
                        .remote_files
                        .apply_dir_error(&host_id, &sw_id, &message);
                }
                if let Some((host_id, sw_id)) =
                    parse_remote_op_pair(&operation, "ReadRemoteWorkspaceFile(")
                    && self
                        .right_files
                        .remote_files
                        .apply_file_error(&host_id, &sw_id, &message)
                {
                    self.right_files.remote_preview = None;
                }
                if let Some((host_id, tid)) =
                    parse_remote_op_pair(&operation, "LoadRemoteThreadChanges(")
                    && crate::right_panel::files::is_permission_denied_message(&message)
                {
                    self.right_files.panel.remote_changes_denied = Some((host_id, tid));
                }
                if operation == "LoadTranscriptUntilSeq" || operation == "SelectThreadAtSeq" {
                    self.pending_prompt_anchor_jump = None;
                }
                if operation == "LoadNewerTranscriptPage" {
                    self.pending_newer_history_thread = None;
                }
                if self
                    .pending_library_asset_jump
                    .as_ref()
                    .is_some_and(|p| p.should_clear_on_rejected_operation(&operation))
                {
                    let cleared = self.pending_library_asset_jump.take();
                    if let Some(cleared) = cleared
                        && cleared.host_id.is_some()
                        && self
                            .store
                            .active_search_jump
                            .as_ref()
                            .is_some_and(|j| j.thread_id == cleared.thread_id)
                    {
                        self.store.set_active_search_jump(None);
                    }
                }
                if operation == "ScanLocalSessions" {
                    self.import_sessions.scanning = false;
                    self.import_sessions.error_message = Some(message.clone());
                    self.show_toast(
                        crate::theme::ToastTone::Error,
                        format!("扫描本地会话失败：{message}"),
                        cx,
                    );
                }
                if operation == "ImportLocalSessions" {
                    self.import_sessions.importing = false;
                    self.import_sessions.error_message = Some(message.clone());
                    self.show_toast(
                        crate::theme::ToastTone::Error,
                        format!("导入本地会话失败：{message}"),
                        cx,
                    );
                }
                if matches!(operation.as_str(), "SubmitPrompt" | "SubmitMediaPrompt")
                    || operation.starts_with("SendRemoteThreadPrompt")
                    || operation.starts_with("SendRemoteAnnotatedPrompt")
                    || operation.starts_with("CreateRemoteThread")
                {
                    // F3: Attribute submit errors strictly to the matched originating submission
                    // scope or explicit `host_id/thread_id` target; never blindly attach an
                    // unmatched late error to whichever unrelated thread the user switched to.
                    let resolved_scope = submit_error_scope
                        .or_else(|| super::compose::parse_remote_submit_error_scope(&operation));
                    if let Some(err_scope) = resolved_scope {
                        self.set_submit_contextual_error_for_scope(
                            err_scope,
                            operation.clone(),
                            message.clone(),
                        );
                    }
                }
                self.last_core_error = Some(format!("{operation}: {message}"));
                true
            }
            CoreEvent::WatchdogStatusUpdated { alerts } => {
                let now = std::time::Instant::now();
                let recovered = crate::thread::watchdog::detect_watchdog_recovered_notice(
                    &self.watchdog_alerts,
                    &alerts,
                    &self.ignored_watchdog_alerts,
                    now,
                );
                // A countdown tick is still the same phase. Expire ignores on recovery or escalation.
                self.ignored_watchdog_alerts.retain(|(id, phase)| {
                    alerts.iter().any(|alert| {
                        &alert.thread_id == id && std::mem::discriminant(&alert.phase) == *phase
                    })
                });
                self.watchdog_expanded_alert_ids
                    .retain(|id| alerts.iter().any(|alert| &alert.thread_id == id));
                self.watchdog_alerts = alerts;
                if let Some(notice) = recovered {
                    self.set_watchdog_recovered_notice(notice, cx);
                } else if let Some(existing) = self.watchdog_recovered_notice.as_ref()
                    && (existing.is_expired(now)
                        || self
                            .watchdog_alerts
                            .iter()
                            .any(|alert| alert.thread_id == existing.thread_id))
                {
                    self.clear_watchdog_recovered_notice();
                }
                self.transcript.remeasure_last_display_row();
                true
            }
            CoreEvent::BtwExplainDelta {
                request_id,
                thread_id: _,
                delta,
            } => {
                let mut applied = false;
                for sess in self.btw_sessions.values_mut() {
                    if sess.apply_delta(&request_id, &delta) {
                        applied = true;
                        break;
                    }
                }
                applied
            }
            CoreEvent::BtwExplainFinished {
                request_id,
                thread_id: _,
                ok,
                error,
            } => {
                let mut applied = false;
                for sess in self.btw_sessions.values_mut() {
                    if sess.apply_finished(&request_id, ok, error.clone()) {
                        applied = true;
                        break;
                    }
                }
                applied
            }
            CoreEvent::PeerGrantsLoaded { grants } => {
                self.peer_grants = grants;
                false
            }
            CoreEvent::PeerGrantUpdated { grant } => {
                if self.remote_stream_batcher.matches_host(&grant.peer_id) {
                    self.clear_remote_stream_batch();
                }
                if let Some(existing) = self
                    .peer_grants
                    .iter_mut()
                    .find(|g| g.peer_id == grant.peer_id)
                {
                    *existing = grant;
                } else {
                    self.peer_grants.push(grant);
                }
                false
            }
            CoreEvent::PeerGrantRevoked { peer_id } => {
                if self.remote_stream_batcher.matches_host(&peer_id) {
                    self.clear_remote_stream_batch();
                }
                let cleared_files = self.right_files.clear_remote_for_host(&peer_id);
                if let Some(existing) = self.peer_grants.iter_mut().find(|g| g.peer_id == peer_id) {
                    existing.revoked_at_ms = Some(workbench_core::store::unix_epoch_ms());
                }
                cleared_files
            }
            CoreEvent::PermissionedPairingCodeGenerated { .. }
            | CoreEvent::PeerInviteCancelled { .. }
            | CoreEvent::ShutdownComplete => false,
        }
    }
}

fn parse_remote_op_pair(operation: &str, prefix: &str) -> Option<(String, String)> {
    let inner = operation.strip_prefix(prefix)?.strip_suffix(')')?;
    let (left, right) = inner.split_once('/')?;
    let left = left.trim();
    let right = right.trim();
    if left.is_empty() || right.is_empty() {
        return None;
    }
    Some((left.to_string(), right.to_string()))
}
