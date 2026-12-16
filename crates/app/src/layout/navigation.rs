use std::time::{Duration, Instant};

use gpui::{Context, PathPromptOptions, Pixels, Point, Window};
use workbench_core::command::UiCommand;
use workbench_core::model::{
    DEFAULT_THREAD_SEARCH_PAGE_SIZE, DEFAULT_TRANSCRIPT_PAGE_SIZE, HarnessKind,
    REMOTE_FORK_UNSUPPORTED_MESSAGE, SearchJumpTarget, SidebarNavTab, ThreadReference,
    TranscriptSearchHit, WorkbenchStore,
};

use crate::sidebar::ThreadContextMenuState;

use super::WorkbenchShell;

const SEARCH_QUERY_DEBOUNCE: Duration = Duration::from_millis(80);

impl WorkbenchShell {
    /// Expands or collapses delegated child rows beneath `parent_thread_id` (`M4-07`).
    pub fn toggle_parent_thread_collapsed(
        &mut self,
        parent_thread_id: String,
        cx: &mut Context<Self>,
    ) {
        if !self.collapsed_parent_threads.remove(&parent_thread_id) {
            self.collapsed_parent_threads.insert(parent_thread_id);
        }
        cx.notify();
    }

    /// Opens the lightweight sidebar right-click context menu for `reference` (`M4-07`).
    pub fn open_thread_context_menu(
        &mut self,
        reference: ThreadReference,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.composer_menu = None;
        self.thread_context_menu = Some(ThreadContextMenuState {
            reference,
            x: f32::from(position.x),
            y: f32::from(position.y),
        });
        cx.notify();
    }

    pub fn dismiss_thread_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.thread_context_menu.take().is_some() {
            cx.notify();
        }
    }

    pub fn begin_sidebar_row_press(
        &mut self,
        thread_id: String,
        focus_interaction_id: Option<String>,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        if self.thread_context_menu.take().is_some() {
            cx.notify();
        }
        self.drag_tracker.begin_press(
            thread_id,
            focus_interaction_id,
            f32::from(position.x),
            f32::from(position.y),
        );
    }

    pub fn begin_remote_sidebar_row_press(
        &mut self,
        host_id: String,
        thread_id: String,
        shared_workspace_id: String,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        if self.thread_context_menu.take().is_some() {
            cx.notify();
        }
        self.drag_tracker.begin_remote_press(
            host_id,
            thread_id,
            shared_workspace_id,
            f32::from(position.x),
            f32::from(position.y),
        );
    }

    pub fn mark_sidebar_drag_started(&mut self) {
        self.drag_tracker.mark_gpui_drag_started();
    }

    pub fn should_suppress_sidebar_row_click(&self, thread_id: &str) -> bool {
        self.drag_tracker.should_suppress_click(thread_id)
    }

    pub fn should_suppress_remote_sidebar_row_click(&self, host_id: &str, thread_id: &str) -> bool {
        self.drag_tracker
            .should_suppress_remote_click(host_id, thread_id)
    }

    pub(super) fn on_search_query_changed(&mut self, query: String, cx: &mut Context<Self>) {
        self.store.set_search_query(query.clone());
        if self.core_handle.is_some() {
            let inbox_only = self.store.filter.inbox_only;
            let expanded_hosts = self.peer_host_groups.expanded_remote_host_ids();
            self.search_debounce_task = Some(cx.spawn(async move |weak, cx| {
                cx.background_executor().timer(SEARCH_QUERY_DEBOUNCE).await;
                let _ = weak.update(cx, |this, _| {
                    this.dispatch_core_command(UiCommand::SearchThreads {
                        query: query.clone(),
                        inbox_only,
                        page: 0,
                        page_size: DEFAULT_THREAD_SEARCH_PAGE_SIZE,
                    });
                    // Only re-query remote hosts that the user has explicitly expanded (never collapsed ones).
                    let trimmed = query.trim();
                    let remote_search = (!trimmed.is_empty()).then(|| trimmed.to_string());
                    for host_id in expanded_hosts {
                        let is_revoked = this
                            .store
                            .paired_peers
                            .iter()
                            .find(|p| p.host_id == host_id)
                            .is_none_or(|p| p.revoked);
                        if !is_revoked {
                            this.store.mark_remote_host_loading(&host_id);
                            this.remote_sync.mark_started(&host_id, Instant::now());
                            if this
                                .try_dispatch_core_command(UiCommand::LoadRemoteHostThreads {
                                    host_id: host_id.clone(),
                                    shared_workspace_id: None,
                                    search: remote_search.clone(),
                                    cursor: None,
                                    limit: 20,
                                })
                                .is_err()
                            {
                                this.remote_sync.mark_finished(&host_id);
                            }
                        }
                    }
                });
            }));
        }
        cx.notify();
    }

    fn dispatch_search_now(&mut self, page: usize) {
        self.search_debounce_task = None;
        if self.core_handle.is_some() {
            let query = self.store.filter.search_query.clone();
            let inbox_only = self.store.filter.inbox_only;
            self.dispatch_core_command(UiCommand::SearchThreads {
                query,
                inbox_only,
                page,
                page_size: DEFAULT_THREAD_SEARCH_PAGE_SIZE,
            });
        }
    }

    pub fn load_more_search_results(&mut self, cx: &mut Context<Self>) {
        if self.core_handle.is_some() && self.store.search_has_more {
            let next_page = self.store.search_page.saturating_add(1);
            self.dispatch_search_now(next_page);
            cx.notify();
        }
    }

    pub fn open_projects_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let vw = f32::from(window.viewport_size().width);
        self.layout.ensure_sidebar_visible(vw);
        self.store.set_nav_tab(SidebarNavTab::Projects);
        self.layout.set_sidebar_nav(SidebarNavTab::Projects);
        self.workspace_path_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    pub fn set_sidebar_nav(&mut self, nav: SidebarNavTab, cx: &mut Context<Self>) {
        if self.store.nav_tab != nav {
            self.store.set_nav_tab(nav);
            self.layout.set_sidebar_nav(nav);
            cx.notify();
        }
    }

    pub fn toggle_inbox_filter(&mut self, cx: &mut Context<Self>) {
        self.store.toggle_inbox_filter();
        self.layout.set_sidebar_nav(self.store.nav_tab);
        self.dispatch_search_now(0);
        if self.store.filter.inbox_only {
            self.sync_paired_remote_hosts_for_inbox();
        }
        cx.notify();
    }

    pub fn clear_sidebar_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.store.set_search_query("");
        self.search_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.dispatch_search_now(0);
        cx.notify();
    }

    pub fn clear_sidebar_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.store.clear_filters();
        self.search_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.dispatch_search_now(0);
        cx.notify();
    }

    pub fn start_new_thread(
        &mut self,
        workspace_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer_menu = None;
        self.flush_pending_draft_save();
        if self.store.active_remote_thread.is_some() && self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::CloseRemoteThread);
        }
        self.store.start_new_thread(workspace_id.as_deref());
        let target_ws_id = workspace_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.store.active_workspace_id);
        if let Some(harness) = crate::project_default_harness_for(target_ws_id, cx) {
            self.store.set_new_thread_harness(harness);
        }
        crate::remember_active_thread_id(cx, None);
        self.question_inputs.clear();
        self.question_textareas.clear();
        self.reset_transcript_for_thread_switch(None, window, cx);
        self.layout
            .close_drawer_if_narrow(f32::from(window.viewport_size().width));
        self.layout.set_sidebar_nav(self.store.nav_tab);
        self.sync_composer_from_store_draft(window, cx);
        self.composer_textarea
            .update(cx, |textarea, cx| textarea.focus(window, cx));
        cx.notify();
    }

    pub fn start_new_thread_with_harness(
        &mut self,
        workspace_id: Option<String>,
        harness: HarnessKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer_menu = None;
        self.flush_pending_draft_save();
        if self.store.active_remote_thread.is_some() && self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::CloseRemoteThread);
        }
        self.store
            .start_new_thread_with_harness(workspace_id.as_deref(), harness);
        crate::remember_active_thread_id(cx, None);
        self.question_inputs.clear();
        self.question_textareas.clear();
        self.reset_transcript_for_thread_switch(None, window, cx);
        self.layout
            .close_drawer_if_narrow(f32::from(window.viewport_size().width));
        self.layout.set_sidebar_nav(self.store.nav_tab);
        self.sync_composer_from_store_draft(window, cx);
        self.composer_textarea
            .update(cx, |textarea, cx| textarea.focus(window, cx));
        cx.notify();
    }

    pub fn select_thread(
        &mut self,
        thread_id: String,
        focus_interaction_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.store.set_active_search_jump(None);
        self.composer_menu = None;
        self.flush_pending_draft_save();
        let was_remote = self.store.active_remote_thread.is_some();
        if was_remote && self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::CloseRemoteThread);
        }
        let prev_thread_id = self.store.active_thread_id.clone();
        if self
            .store
            .select_thread(&thread_id, focus_interaction_id.as_deref())
        {
            let same_thread = !was_remote && prev_thread_id.as_deref() == Some(thread_id.as_str());
            if same_thread {
                if let (Some(thread), Some(target_id)) = (
                    self.store.active_thread(),
                    self.store.focused_interaction_id.as_deref(),
                ) {
                    self.transcript
                        .focus_interaction_in_active_thread(thread, target_id);
                }
            } else {
                self.pending_history_anchor = None;
                self.question_inputs.clear();
                self.question_textareas.clear();
                let focused_id = self.store.focused_interaction_id.clone();
                self.reset_transcript_for_thread_switch(focused_id.as_deref(), window, cx);
                if self.core_handle.is_some() {
                    if !WorkbenchStore::is_optimistic_thread_id(&thread_id) {
                        self.dispatch_core_command(UiCommand::SelectThread {
                            thread_id,
                            tail_limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
                        });
                    }
                } else {
                    self.ensure_question_inputs_for_active_thread(window, cx);
                    self.clear_active_unread_changes_if_viewing(Some(f32::from(
                        window.viewport_size().width,
                    )));
                }
            }
            self.sync_composer_from_store_draft(window, cx);
            self.layout
                .close_drawer_if_narrow(f32::from(window.viewport_size().width));
            crate::remember_active_thread_id(cx, self.store.active_thread_id.clone());
            cx.notify();
        }
    }

    /// Switches to `thread_id` and scrolls/highlights the matched transcript message (`V3-16`).
    pub fn select_thread_at_search_hit(
        &mut self,
        thread_id: String,
        hit: TranscriptSearchHit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer_menu = None;
        self.flush_pending_draft_save();
        let was_remote = self.store.active_remote_thread.is_some();
        if was_remote && self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::CloseRemoteThread);
        }
        let prev_thread_id = self.store.active_thread_id.clone();
        let jump_target = SearchJumpTarget {
            thread_id: thread_id.clone(),
            item_seq: hit.item_seq,
            item_id: hit.item_id,
            query: self.store.filter.search_query.clone(),
            source_highlight: hit.source_highlight,
        };
        if self.store.select_thread(&thread_id, None) {
            self.store.set_active_search_jump(Some(jump_target));
            let same_thread = !was_remote && prev_thread_id.as_deref() == Some(thread_id.as_str());
            if same_thread && self.reveal_active_search_jump_target(cx) {
                self.sync_composer_from_store_draft(window, cx);
                crate::remember_active_thread_id(cx, self.store.active_thread_id.clone());
                cx.notify();
                return;
            }

            self.pending_history_anchor = None;
            self.question_inputs.clear();
            self.question_textareas.clear();
            self.reset_transcript_for_thread_switch(None, window, cx);
            if self.core_handle.is_some() {
                if !WorkbenchStore::is_optimistic_thread_id(&thread_id) {
                    self.dispatch_core_command(UiCommand::SelectThreadAtSeq {
                        thread_id,
                        target_seq: hit.item_seq,
                        tail_limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
                    });
                }
            } else {
                self.ensure_question_inputs_for_active_thread(window, cx);
                self.clear_active_unread_changes_if_viewing(Some(f32::from(
                    window.viewport_size().width,
                )));
                let _ = self.reveal_active_search_jump_target(cx);
            }
            self.sync_composer_from_store_draft(window, cx);
            self.layout
                .close_drawer_if_narrow(f32::from(window.viewport_size().width));
            crate::remember_active_thread_id(cx, self.store.active_thread_id.clone());
            cx.notify();
        }
    }

    pub fn select_workspace(&mut self, workspace_id: String, cx: &mut Context<Self>) {
        let workspace_path = self
            .store
            .workspace_by_id(&workspace_id)
            .map(|w| w.path.clone());
        if self.store.select_workspace(&workspace_id) {
            if self.store.active_thread_id.is_none()
                && let Some(harness) = crate::project_default_harness_for(&workspace_id, cx)
            {
                self.store.set_new_thread_harness(harness);
            }
            self.sync_right_files_workspace_state(cx);
            if self.core_handle.is_some()
                && let Some(path) = workspace_path
            {
                // Persist `last_active_at_ms` in SQLite so the switched project stays pinned on top.
                self.dispatch_core_command(UiCommand::OpenWorkspace { path });
            }
            cx.notify();
        }
    }

    pub fn set_project_worktree_policy(
        &mut self,
        project_id: String,
        policy: workbench_core::model::WorktreePolicy,
        cx: &mut Context<Self>,
    ) {
        self.store.set_workspace_worktree_policy(&project_id, policy);
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::SetProjectWorktreePolicy { project_id, policy });
        }
        cx.notify();
    }

    pub fn prompt_open_local_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("选择本地工作区目录".into()),
        });
        self.folder_picker_task = Some(cx.spawn_in(window, async move |weak, cx| {
            let Ok(Ok(Some(paths))) = receiver.await else {
                return;
            };
            let Some(dir) = paths.into_iter().next() else {
                return;
            };
            let path_str = dir.to_string_lossy().into_owned();
            let _ = weak.update_in(cx, |this, window, cx| {
                this.open_workspace_path(path_str, window, cx);
            });
        }));
    }

    fn open_workspace_path(&mut self, raw: String, window: &mut Window, cx: &mut Context<Self>) {
        if raw.trim().is_empty() {
            return;
        }
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::OpenWorkspace { path: raw });
            self.workspace_path_input
                .update(cx, |input, cx| input.set_value("", window, cx));
            cx.notify();
            return;
        }
        if self.store.open_local_workspace(&raw).is_some() {
            self.sync_right_files_workspace_state(cx);
            self.workspace_path_input
                .update(cx, |input, cx| input.set_value("", window, cx));
            cx.notify();
        }
    }

    pub fn submit_local_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.workspace_path_input.read(cx).value().to_string();
        self.open_workspace_path(raw, window, cx);
    }

    /// Triggers native/fallback thread forking for `source_thread_id` (optionally anchored to
    /// `fork_from_item_id`) (`V3-19`). Rejects remote peer threads explicitly without local spoofing.
    pub fn fork_thread(
        &mut self,
        source_thread_id: String,
        fork_from_item_id: Option<String>,
        remote_host_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.thread_context_menu = None;
        self.composer_menu = None;
        self.flush_pending_draft_save();

        if remote_host_id
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
        {
            self.last_core_error = Some(REMOTE_FORK_UNSUPPORTED_MESSAGE.to_string());
            if self.core_handle.is_some() {
                self.dispatch_core_command(UiCommand::ForkThread {
                    source_thread_id,
                    fork_from_item_seq: None,
                    fork_from_item_id,
                    remote_host_id,
                });
            }
            cx.notify();
            return;
        }

        let fork_from_item_seq = fork_from_item_id
            .as_deref()
            .and_then(|id| self.store.active_thread_item_seqs.get(id).copied());

        if self.core_handle.is_some() {
            if WorkbenchStore::is_optimistic_thread_id(&source_thread_id) {
                self.last_core_error = Some("会话正在创建中，请稍候再执行分叉".to_string());
                cx.notify();
                return;
            }
            self.last_core_error = None;
            self.dispatch_core_command(UiCommand::ForkThread {
                source_thread_id,
                fork_from_item_seq,
                fork_from_item_id,
                remote_host_id: None,
            });
            cx.notify();
            return;
        }

        match self
            .store
            .fork_thread_in_memory(&source_thread_id, fork_from_item_id.as_deref())
        {
            Ok((_new_tid, _info)) => {
                self.last_core_error = None;
                self.mention_pinned_loaded_key = None;
                self.question_inputs.clear();
                self.question_textareas.clear();
                self.reset_transcript_for_thread_switch(None, window, cx);
                self.sync_composer_from_store_draft(window, cx);
                self.sync_right_files_workspace_state(cx);
                crate::remember_active_thread_id(cx, self.store.active_thread_id.clone());
                self.composer_textarea
                    .update(cx, |textarea, cx| textarea.focus(window, cx));
            }
            Err(err) => {
                self.last_core_error = Some(err);
            }
        }
        cx.notify();
    }

    /// Navigates from a forked thread's top origin bar back to its source thread and optional
    /// branch point `fork_item_seq` (`V3-19`).
    pub fn jump_to_fork_origin(
        &mut self,
        source_thread_id: String,
        fork_item_seq: Option<i64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer_menu = None;
        self.thread_context_menu = None;
        self.flush_pending_draft_save();
        let was_remote = self.store.active_remote_thread.is_some();
        if was_remote && self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::CloseRemoteThread);
        }

        let switched = self.store.select_thread(&source_thread_id, None);
        if !switched && self.core_handle.is_none() {
            self.last_core_error = Some("原会话已不存在或已不在当前列表中".to_string());
            cx.notify();
            return;
        }
        self.last_core_error = None;
        self.pending_history_anchor = None;
        self.question_inputs.clear();
        self.question_textareas.clear();

        if let Some(seq) = fork_item_seq.filter(|&s| s > 0) {
            let matched_item_id = self
                .store
                .threads
                .iter()
                .find(|t| t.id == source_thread_id)
                .and_then(|t| t.transcript.get((seq as usize).saturating_sub(1)))
                .map(|it| it.id().to_string())
                .unwrap_or_default();
            self.store.set_active_search_jump(Some(SearchJumpTarget {
                thread_id: source_thread_id.clone(),
                item_seq: seq,
                item_id: matched_item_id,
                query: String::new(),
                source_highlight: None,
            }));
        } else {
            self.store.set_active_search_jump(None);
        }

        self.reset_transcript_for_thread_switch(None, window, cx);
        if self.core_handle.is_some() {
            if let Some(seq) = fork_item_seq.filter(|&s| s > 0) {
                self.dispatch_core_command(UiCommand::SelectThreadAtSeq {
                    thread_id: source_thread_id,
                    target_seq: seq,
                    tail_limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
                });
            } else {
                self.dispatch_core_command(UiCommand::SelectThread {
                    thread_id: source_thread_id,
                    tail_limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
                });
            }
        } else {
            if let Some(seq) = fork_item_seq.filter(|&s| s > 0) {
                let target_idx = (seq as usize).saturating_sub(1);
                if self
                    .store
                    .active_thread()
                    .is_some_and(|t| target_idx < t.transcript.len())
                {
                    self.transcript.scroll_to_item(target_idx);
                }
            }
            self.ensure_question_inputs_for_active_thread(window, cx);
            self.clear_active_unread_changes_if_viewing(Some(f32::from(
                window.viewport_size().width,
            )));
        }
        self.sync_composer_from_store_draft(window, cx);
        self.sync_right_files_workspace_state(cx);
        crate::remember_active_thread_id(cx, self.store.active_thread_id.clone());
        cx.notify();
    }
}
