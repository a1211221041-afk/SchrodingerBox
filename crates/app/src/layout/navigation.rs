use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use gpui::{AppContext as _, Context, PathPromptOptions, Pixels, Point, Window};
use workbench_core::command::UiCommand;
use workbench_core::model::{
    DEFAULT_THREAD_SEARCH_PAGE_SIZE, DEFAULT_TRANSCRIPT_PAGE_SIZE, DraftPayload, HarnessKind,
    REMOTE_FORK_UNSUPPORTED_MESSAGE, SearchJumpTarget, SidebarNavTab, ThreadReference,
    ThreadSummary, TranscriptSearchHit, WorkbenchStore,
};
use workbench_core::store::WorkbenchDb;

use crate::composer::slash::ConfirmedSlashCommand;
use crate::sidebar::{
    ArchiveThreadConfirmState, RenameThreadModalState, ThreadContextMenuState,
    WorkspaceContextMenuState,
};

use super::WorkbenchShell;

use crate::right_panel::files::{AssetSourceLocation, GitRow, git_snapshot};
use crate::right_panel::{self, ChangeSource, InspectorPage, Request, Target};
use crate::thread::annotations::DiffAnchor;
use gpui_component::input::TextareaState;
use workbench_core::model::{InteractionResolution, PendingInteractionKind};
use workbench_core::peer::RemoteInteractionAction;

impl WorkbenchShell {
    pub(crate) fn current_inspector_scope_id(&self) -> Option<String> {
        self.store
            .active_display_thread()
            .map(|t| t.id.clone())
    }

    pub(crate) fn inspector_return_page_for_ui(&self) -> Option<InspectorPage> {
        if self.inspector_page.is_permanent() {
            return None;
        }
        let current_scope = self.current_inspector_scope_id();
        self.inspector_return_page
            .as_ref()
            .filter(|(_, scope)| scope == &current_scope)
            .map(|(page, _)| *page)
            .or(Some(self.inspector_permanent_pref))
    }

    /// Single authoritative right-inspector navigation entry (`005` / E1).
    pub(crate) fn open_inspector(
        &mut self,
        page: InspectorPage,
        user_initiated: bool,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if self.inspector_page.is_permanent() && !page.is_permanent() {
            self.inspector_return_page =
                Some((self.inspector_page, self.current_inspector_scope_id()));
        } else if page.is_permanent() {
            self.inspector_return_page = None;
            if user_initiated {
                self.inspector_permanent_pref = page;
            }
        }
        self.inspector_page = page;
        self.pending_panel = page == InspectorPage::Pending;
        let core_tab = page.to_core_tab();
        self.right_panel_tab = core_tab;

        if user_initiated {
            self.initial_panel_pending = false;
            self.workspace_quick_menu = None;
            self.header_more_menu_open = false;
            self.tree_overlay = false;
            let vw = window
                .as_ref()
                .map(|w| f32::from(w.viewport_size().width))
                .unwrap_or(self.last_viewport_width);
            if let Some(w) = window.as_deref() {
                self.capture_overlay_restore_focus(w, cx);
            }
            self.layout.ensure_right_panel_visible(vw);
            self.last_right_panel_visible = self.layout.metrics(vw, 900.0).right_panel_visible;
            if page.is_permanent() {
                self.layout.set_right_panel_tab(core_tab);
            } else {
                // Temporary subpages sync core tab without overwriting user's permanent preference.
                self.layout.right_panel_tab = core_tab;
            }
        }
        if page == InspectorPage::Library {
            self.ensure_right_files_root_loaded(cx);
        }
        if page == InspectorPage::Context {
            self.maybe_refresh_bili_on_demand(false, cx);
        }
        if page == InspectorPage::Changes {
            if self.store.active_remote_thread.is_some() {
                self.request_remote_thread_changes_if_eligible();
            } else if self.right_files.panel.change_source == ChangeSource::Git
                && self.git_dir() != self.right_files.panel.dir
            {
                self.refresh_git(self.right_files.panel.row.clone(), cx);
            }
        }
        cx.notify();
    }

    pub(crate) fn select_inspector_page(
        &mut self,
        page: InspectorPage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_inspector(page, true, Some(window), cx);
    }

    pub(crate) fn return_from_inspector_subpage(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = self
            .inspector_return_page_for_ui()
            .unwrap_or(self.inspector_permanent_pref);
        self.inspector_return_page = None;
        self.right_files.panel.focus_change_path = None;
        self.open_inspector(target, true, Some(window), cx);
    }

    pub(crate) fn open_pending_request(
        &mut self,
        req: Request,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.right_files.panel.submitting.is_some() {
            return;
        }
        self.right_files.panel.selected = Some(req);
        self.open_inspector(InspectorPage::Pending, true, Some(window), cx);
    }

    pub(crate) fn open_pending_list(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.right_files.panel.submitting.is_some() {
            return;
        }
        self.right_files.panel.selected = None;
        self.open_inspector(InspectorPage::Pending, true, Some(window), cx);
    }

    pub(crate) fn set_change_source(
        &mut self,
        source: ChangeSource,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let effective = if self.store.active_remote_thread.is_some() {
            ChangeSource::Confirmed
        } else {
            source
        };
        self.right_files.panel.change_source = effective;
        if effective == ChangeSource::Git {
            self.refresh_git(self.right_files.panel.row.clone(), cx);
        }
        cx.notify();
    }

    /// Post-paint foreground read-mark gate (`005` / E2).
    pub(crate) fn maybe_mark_changes_read_after_paint(
        &mut self,
        expected_thread_id: &str,
        expected_revision: u64,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !window.is_window_active()
            || self.store.active_remote_thread.is_some()
            || !self.last_right_panel_visible
            || self.inspector_page != InspectorPage::Changes
            || self.right_files.panel.change_source != ChangeSource::Confirmed
            || self.has_blocking_modal_overlay(cx)
            || self.right_files.panel.changes_revision != expected_revision
            || self.store.active_thread_id.as_deref() != Some(expected_thread_id)
        {
            return;
        }
        if !workbench_core::layout::should_auto_mark_changes_read(
            window.is_window_active(),
            self.last_right_panel_visible,
            self.inspector_page.to_core_tab(),
            false,
        ) {
            return;
        }
        self.right_files.panel.presented_changes =
            Some((expected_thread_id.to_string(), expected_revision));
        if self.store.mark_thread_changes_read(expected_thread_id) {
            self.dispatch_core_command(UiCommand::MarkChangesRead {
                thread_id: expected_thread_id.to_string(),
            });
            cx.notify();
        }
    }

    pub(super) fn sync_inspector(&mut self, visible: bool, cx: &mut Context<Self>) {
        self.watch_diff_annotations(cx);
        if !visible {
            self.right_files.panel.pages.clear();
            self.right_files.panel.older.clear();
            return;
        }
        let state = &mut self.right_files.panel;
        let review = (self.inspector_page == InspectorPage::Pending)
            .then(|| {
                state
                    .selected
                    .as_ref()
                    .filter(|r| !r.key.remote)
                    .map(|r| &r.key.thread)
            })
            .flatten();
        state.pages.retain(|id, _| Some(id) == review);
        state.older.retain(|id, _| Some(id) == review);
        match self.inspector_page {
            InspectorPage::Pending => {
                if let Some(r) = &self.right_files.panel.selected
                    && !r.key.remote
                    && r.kind == PendingInteractionKind::Approval
                    && !self.right_files.panel.receipts.contains_key(&r.key)
                    && self.right_files.panel.detail(&self.store, &r.key).is_none()
                    && r.key.pending(&self.store)
                {
                    let id = r.key.thread.clone();
                    let older = self.right_files.panel.older.contains_key(&id);
                    self.load_inspector_page(&id, older, cx);
                }
            }
            InspectorPage::Changes => {
                if self.right_files.panel.change_source == ChangeSource::Git
                    && self.store.active_remote_thread.is_none()
                    && self.git_dir() != self.right_files.panel.dir
                {
                    self.refresh_git(None, cx);
                }
            }
            InspectorPage::Library
            | InspectorPage::Context
            | InspectorPage::Background
            | InspectorPage::Explain => {}
        }
    }

    /// Entry point for a Watch approval row or an explicit approval focus request.
    /// A stale explicit target must not silently fall back to the first pending approval.
    pub(crate) fn focus_inspector_target(
        &mut self,
        host: Option<&str>,
        workspace: Option<&str>,
        thread: &str,
        interaction: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(r) = right_panel::requests(&self.store).into_iter().find(|r| {
            r.key.remote == host.is_some()
                && host.is_none_or(|h| h == r.key.host)
                && workspace.is_none_or(|w| w == r.key.workspace)
                && r.key.thread == thread
                && r.key.interaction == interaction
                && r.kind == PendingInteractionKind::Approval
        }) else {
            return false;
        };
        if self.right_files.panel.submitting.is_some() {
            return false;
        }
        self.right_files.panel.selected = Some(r);
        self.open_inspector(InspectorPage::Pending, true, Some(window), cx);
        true
    }

    pub(crate) fn review_request(&mut self, r: Request, cx: &mut Context<Self>) {
        if self.right_files.panel.submitting.is_none() {
            self.right_files.panel.selected = Some(r);
            self.open_inspector(InspectorPage::Pending, true, None, cx);
        }
    }

    pub(crate) fn toggle_reason(
        &mut self,
        key: &Target,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let state = &mut self.right_files.panel;
        if state.expanded_reason.as_ref() == Some(key) {
            state.expanded_reason = None;
        } else {
            let input = state.reasons.entry(key.clone()).or_insert_with(|| {
                cx.new(|cx| {
                    TextareaState::new(window, cx)
                        .placeholder("拒绝理由（可选）")
                        .auto_grow(3, 3)
                        .submit_on_enter(false)
                })
            });
            input.update(cx, |input, cx| input.focus(window, cx));
            state.expanded_reason = Some(key.clone());
        }
        cx.notify();
    }

    pub(crate) fn decide(&mut self, key: &Target, approved: bool, cx: &mut Context<Self>) {
        let state = &self.right_files.panel;
        if self.inspector_page != InspectorPage::Pending
            || !self.last_right_panel_visible
            || state.selected.as_ref().map(|r| &r.key) != Some(key)
            || state.submitting.is_some()
            || state.receipts.contains_key(key)
            || !key.pending(&self.store)
            || (approved && state.detail(&self.store, key).is_none())
        {
            return;
        }
        let input = state.reasons.get(key).map(|i| i.read(cx));
        if input.is_some_and(|i| i.is_composing()) {
            return;
        }
        let note = input
            .filter(|_| !approved)
            .map(|i| i.value().trim().to_string())
            .filter(|s| !s.is_empty());
        self.right_files.panel.submitting = Some(key.clone());
        if self.core_handle.is_none() {
            // Legacy resolve_approval chooses the active remote by thread ID. Never let an
            // unrelated remote with a colliding ID absorb a local decision.
            let remote_match = self.store.active_remote_thread().is_some_and(|r| {
                r.summary.thread_id == key.thread
                    && r.host_id == key.host
                    && r.shared_workspace_id == key.workspace
            });
            if (key.remote && remote_match)
                || (!key.remote
                    && self
                        .store
                        .active_remote_thread()
                        .is_none_or(|r| r.summary.thread_id != key.thread))
            {
                self.resolve_approval(
                    key.thread.clone(),
                    key.interaction.clone(),
                    approved,
                    note,
                    cx,
                );
            }
            self.right_files.panel.submitting = None;
            if !key.pending(&self.store) {
                self.right_files.panel.receipts.insert(
                    key.clone(),
                    if approved {
                        "已批准，等待执行"
                    } else {
                        "已拒绝，等待回应"
                    }
                    .into(),
                );
            } else {
                self.show_toast(crate::theme::ToastTone::Error, "审批未送达", cx);
            }
        } else {
            let cmd = if key.remote {
                UiCommand::ResolveRemoteInteraction {
                    host_id: key.host.clone(),
                    thread_id: key.thread.clone(),
                    shared_workspace_id: Some(key.workspace.clone()),
                    interaction_id: key.interaction.clone(),
                    action: RemoteInteractionAction::Approval { approved, note },
                }
            } else {
                UiCommand::ResolveApproval {
                    thread_id: key.thread.clone(),
                    interaction_id: key.interaction.clone(),
                    approved,
                    note,
                }
            };
            if let Err(err) = self.try_dispatch_core_command(cmd) {
                self.right_files.panel.submitting = None;
                self.show_toast(crate::theme::ToastTone::Error, err, cx);
            } else {
                // The core deliberately emits no second resolution for an already-settled
                // interaction. Never unlock the old button or infer success from silence.
                let expected = key.clone();
                self.right_files.panel.decision_timeout = Some(cx.spawn(async move |weak, cx| {
                    cx.background_executor()
                        .timer(Duration::from_secs(30))
                        .await;
                    let _ = weak.update(cx, |this, cx| {
                        let state = &mut this.right_files.panel;
                        if state.submitting.as_ref() == Some(&expected) {
                            state.submitting = None;
                            state
                                .receipts
                                .insert(expected, "未收到回执 · 请到来源会话核实".into());
                            cx.notify();
                        }
                    });
                }));
            }
        }
        cx.notify();
    }

    pub(super) fn decision_receipt(
        &mut self,
        remote: Option<&str>,
        workspace: Option<&str>,
        thread: &str,
        interaction: &str,
        resolution: Option<&InteractionResolution>,
    ) {
        let state = &mut self.right_files.panel;
        let Some(key) = state.submitting.as_ref() else {
            return;
        };
        if key.thread != thread
            || key.interaction != interaction
            || key.remote != remote.is_some()
            || remote.is_some_and(|h| h != key.host)
            || workspace.is_some_and(|w| w != key.workspace)
        {
            return;
        }
        let msg = match resolution {
            Some(InteractionResolution::Approved { .. }) => "已批准，等待执行",
            Some(InteractionResolution::Rejected { .. }) => "已拒绝，等待回应",
            _ => "请求已失效 · 不可操作",
        };
        state.receipts.insert(key.clone(), msg.into());
        state.reasons.remove(key);
        state.decision_timeout = None;
        state.submitting = None;
    }

    /// Fetch a read-only SQLite window without SelectThread, which evicts the parent's view.
    pub(crate) fn load_inspector_page(&mut self, id: &str, older: bool, _cx: &mut Context<Self>) {
        let state = &mut self.right_files.panel;
        if self.core_handle.is_none()
            || state.fetching.contains(id)
            || (!older && state.pages.contains_key(id))
        {
            return;
        }
        let before_seq = if older {
            let Some(seq) = state.older.get(id) else {
                return;
            };
            *seq
        } else {
            i64::MAX
        };
        state.fetching.insert(id.into());
        if self
            .try_dispatch_core_command(UiCommand::LoadOlderTranscriptPage {
                thread_id: id.into(),
                before_seq,
                limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
            })
            .is_err()
        {
            self.right_files.panel.fetching.remove(id);
            self.right_files.panel.pages.insert(id.into(), vec![]);
            self.right_files.panel.older.remove(id);
        }
    }
}

impl WorkbenchShell {
    fn git_dir(&self) -> Option<String> {
        if self.store.active_remote_thread.is_some() {
            return None;
        }
        self.store
            .active_thread()
            .and_then(|t| self.store.thread_worktree_for(&t.id))
            .map(|wt| wt.path.clone())
            .or_else(|| self.eligible_local_files_root())
    }

    pub(crate) fn refresh_git_current(&mut self, cx: &mut Context<Self>) {
        let row = self.right_files.panel.row.clone();
        self.refresh_git(row, cx);
    }

    pub(crate) fn refresh_git(&mut self, row: Option<GitRow>, cx: &mut Context<Self>) {
        let dir = self.git_dir();
        let expected_scope = self.store.active_thread_id.clone();
        let state = &mut self.right_files.panel;
        state.git_request_gen = state.git_request_gen.saturating_add(1);
        let req_gen = state.git_request_gen;
        state.dir = dir.clone();
        if state.row != row {
            state.extra_lines = 0;
        }
        state.row = row.clone();
        state.git_task = None;
        state.snapshot = None;
        let Some(dir) = dir else {
            return;
        };
        let expected_dir = dir.clone();
        let expected_row = row.clone();
        state.git_task = Some(cx.spawn(async move |weak, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { git_snapshot(&dir, row.as_ref()) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                // Guard against stale async Git responses after scope/row/refresh changes (`005` / E2).
                if this.store.active_remote_thread.is_some()
                    || this.store.active_thread_id != expected_scope
                    || this.right_files.panel.git_request_gen != req_gen
                    || this.right_files.panel.dir.as_deref() != Some(expected_dir.as_str())
                    || this.right_files.panel.row != expected_row
                {
                    return;
                }
                this.right_files.panel.snapshot = Some(result);
                cx.notify();
            });
        }));
    }

    pub(crate) fn more_diff_lines(&mut self, cx: &mut Context<Self>) {
        self.right_files.panel.extra_lines += 300;
        cx.notify();
    }

    pub(crate) fn show_changes(&mut self, confirmed: bool, cx: &mut Context<Self>) {
        self.right_files.panel.change_source = if confirmed {
            ChangeSource::Confirmed
        } else {
            ChangeSource::Git
        };
        if !confirmed {
            self.refresh_git(self.right_files.panel.row.clone(), cx);
        }
        cx.notify();
    }

    pub(crate) fn edit_diff(
        &mut self,
        line: DiffAnchor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.store.active_remote_thread.is_some()
            || self.store.is_viewing_archived_thread()
            || self.store.active_thread_id.as_ref() != Some(&line.thread)
        {
            return;
        }
        let panel = &mut self.right_files.panel;
        if let Some((previous, input)) = panel.editors.get(&line.thread) {
            if previous == &line {
                input.update(cx, |input, cx| input.focus(window, cx));
                return;
            }
            if !input.read(cx).value().trim().is_empty() || input.read(cx).is_composing() {
                self.show_toast(
                    crate::theme::ToastTone::Error,
                    "请先保存或取消正在编辑的批注",
                    cx,
                );
                return;
            }
        }
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("写下针对这一行的批注…")
                .auto_grow(3, 5)
                .submit_on_enter(false)
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        panel.editors.insert(line.thread.clone(), (line, input));
        cx.notify();
    }

    pub(crate) fn finish_diff(&mut self, save: bool, cx: &mut Context<Self>) {
        let Some(thread) = self.store.active_thread_id.clone() else {
            return;
        };
        let Some((line, input)) = self.right_files.panel.editors.get(&thread) else {
            return;
        };
        if input.read(cx).is_composing() {
            return;
        }
        if save {
            if self.store.active_remote_thread.is_some()
                || self.store.is_viewing_archived_thread()
                || self.store.active_thread_id.as_ref() != Some(&line.thread)
            {
                return;
            }
            let note = input.read(cx).value().trim().to_string();
            if note.is_empty() {
                return;
            }
            let id = loop {
                let id = format!("diff-{}", self.next_annotation_seq);
                self.next_annotation_seq = self.next_annotation_seq.saturating_add(1);
                if !self
                    .store
                    .draft_annotations_for(Some(&line.thread))
                    .iter()
                    .any(|a| a.id == id)
                {
                    break id;
                }
            };
            let ann = line.annotation(id, note);
            let payload = self.store.upsert_draft_annotation(Some(&line.thread), ann);
            if self.core_handle.is_some() {
                self.schedule_draft_save(payload, cx);
            }
        }
        self.right_files.panel.editors.remove(&thread);
        cx.notify();
    }

    pub(crate) fn remove_diff(&mut self, thread: &str, id: &str, cx: &mut Context<Self>) {
        if self.store.active_remote_thread.is_none()
            && self.store.active_thread_id.as_deref() == Some(thread)
        {
            self.right_files.panel.current_lines.remove(id);
            self.remove_draft_annotation(id.into(), cx);
        }
    }

    pub(crate) fn rebind_diff(&mut self, id: &str, next: &DiffAnchor, cx: &mut Context<Self>) {
        if self.store.active_remote_thread.is_some()
            || self.store.is_viewing_archived_thread()
            || self.store.active_thread_id.as_ref() != Some(&next.thread)
        {
            return;
        }
        let Some(mut ann) = self
            .store
            .draft_annotations_for(Some(&next.thread))
            .iter()
            .find(|a| a.id == id)
            .cloned()
        else {
            return;
        };
        if !DiffAnchor::decode(&ann).is_some_and(|a| {
            a.stale && a.thread == next.thread && a.root == next.root && a.path == next.path
        }) || self
            .right_files
            .panel
            .current_lines
            .get(id)
            .and_then(Option::as_ref)
            != Some(next)
        {
            return;
        }
        next.rebind(&mut ann);
        let payload = self.store.upsert_draft_annotation(Some(&next.thread), ann);
        if self.core_handle.is_some() {
            self.schedule_draft_save(payload, cx);
        }
        self.right_files.panel.current_lines.remove(id);
        cx.notify();
    }

    /// Only watch drafts with line annotations. Git reads stay off the GPUI thread;
    /// a delayed result may never overwrite an edited note or a replacement binding.
    fn watch_diff_annotations(&mut self, cx: &mut Context<Self>) {
        let active = self.store.active_thread_id.clone().filter(|_| {
            self.store.active_remote_thread.is_none() && !self.store.is_viewing_archived_thread()
        });
        let state = &mut self.right_files.panel;
        if state.watching != active {
            state.checking = None;
            state.current_lines.clear();
            state.watching = active.clone();
        }
        let Some(thread) = active else {
            return;
        };
        if state.checking.is_some() {
            return;
        }
        let bindings: Vec<_> = self
            .store
            .draft_annotations_for(Some(&thread))
            .iter()
            .filter_map(|ann| Some((ann.id.clone(), DiffAnchor::decode(ann)?)))
            .collect();
        if bindings.is_empty() {
            return;
        }
        state.checking = Some(cx.spawn(async move |weak, cx| {
            let updates = cx
                .background_executor()
                .spawn(async move {
                    bindings
                        .into_iter()
                        .map(|(id, line)| {
                            let current = line.current();
                            (id, line, current)
                        })
                        .collect::<Vec<_>>()
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.store.active_thread_id.as_ref() != Some(&thread)
                    || this.store.active_remote_thread.is_some()
                    || this.store.is_viewing_archived_thread()
                {
                    return;
                }
                let mut changed = false;
                for (id, mut line, current) in updates {
                    let Some(mut ann) = this
                        .store
                        .draft_annotations_for(Some(&thread))
                        .iter()
                        .find(|a| a.id == id && DiffAnchor::decode(a).as_ref() == Some(&line))
                        .cloned()
                    else {
                        continue;
                    };
                    if !line.stale && (line.thread != thread || current.as_ref() != Some(&line)) {
                        line.mark_stale(&mut ann);
                        let payload = this.store.upsert_draft_annotation(Some(&thread), ann);
                        if this.core_handle.is_some() {
                            this.schedule_draft_save(payload, cx);
                        }
                        changed = true;
                    }
                    if line.stale && this.right_files.panel.current_lines.get(&id) != Some(&current)
                    {
                        this.right_files.panel.current_lines.insert(id, current);
                        changed = true;
                    }
                }
                if changed {
                    cx.notify();
                }
            });
            cx.background_executor().timer(Duration::from_secs(2)).await;
            let _ = weak.update(cx, |this, cx| {
                this.right_files.panel.checking = None;
                this.watch_diff_annotations(cx);
            });
        }));
    }
}

const SEARCH_QUERY_DEBOUNCE: Duration = Duration::from_millis(80);

/// Resolves the effective default engine for creating a brand-new thread (`V4-16`).
///
/// Priority order:
/// 1. Explicit selection (e.g. split menu `▾` or empty-state picker)
/// 2. Current project's remembered default (Settings) or most-recent engine
/// 3. Application most-recent engine or global default preference
/// 4. Fallback `HarnessKind::Codex`
pub fn resolve_new_thread_harness(
    explicit_harness: Option<HarnessKind>,
    project_default_harness: Option<HarnessKind>,
    project_recent_harness: Option<HarnessKind>,
    app_recent_harness: Option<HarnessKind>,
    global_default_harness: Option<HarnessKind>,
) -> HarnessKind {
    explicit_harness
        .or(project_default_harness)
        .or(project_recent_harness)
        .or(app_recent_harness)
        .or(global_default_harness)
        .unwrap_or(HarnessKind::Codex)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StashedEmptyDraft {
    pub payload: DraftPayload,
    pub confirmed_slash: Option<ConfirmedSlashCommand>,
}

/// Protects per-workspace empty-state composer drafts across workspace switches (`V4-17`).
///
/// `WorkbenchStore` shares a single `None` draft slot across the empty state; this cache tracks
/// which workspace currently owns that slot and automatically stashes/restores non-empty drafts
/// whenever the active workspace changes so drafts are never lost and never silently sent to the
/// wrong project.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceEmptyDraftCache {
    pub owner_workspace_id: Option<String>,
    pub stashed: BTreeMap<String, StashedEmptyDraft>,
}

impl WorkspaceEmptyDraftCache {
    fn has_non_empty_content(
        payload: &DraftPayload,
        slash: Option<&ConfirmedSlashCommand>,
    ) -> bool {
        !payload.text.is_empty()
            || !payload.references.is_empty()
            || !payload.annotations.is_empty()
            || !payload.images.is_empty()
            || !payload.files.is_empty()
            || slash.is_some()
    }

    pub fn stashed_workspace_ids(&self) -> BTreeSet<String> {
        self.stashed.keys().cloned().collect()
    }

    pub fn needs_reconcile(&self, active_workspace_id: &str) -> bool {
        !active_workspace_id.is_empty()
            && self.owner_workspace_id.as_deref() != Some(active_workspace_id)
    }

    /// Stashes the current `None` empty-state draft under its owning workspace and restores any
    /// stashed empty-state draft belonging to `next_workspace_id`.
    pub fn switch_empty_workspace(
        &mut self,
        store: &mut WorkbenchStore,
        confirmed_slash_commands: &mut BTreeMap<Option<String>, ConfirmedSlashCommand>,
        prev_workspace_id: &str,
        next_workspace_id: &str,
    ) -> bool {
        if next_workspace_id.is_empty() {
            return false;
        }
        let current_owner = self
            .owner_workspace_id
            .clone()
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| prev_workspace_id.to_string());
        if self.owner_workspace_id.is_some() && current_owner == next_workspace_id {
            // D1: If an optimistic rollback stashed a draft under `next_workspace_id` while
            // `owner_workspace_id` remained unchanged and the live `None` slot is empty, restore it.
            let live_empty = !Self::has_non_empty_content(
                &store.draft_payload_for(None),
                confirmed_slash_commands.get(&None),
            );
            if live_empty && let Some(mut saved) = self.stashed.remove(next_workspace_id) {
                let next_ver = store
                    .draft_version_for(None)
                    .max(saved.payload.version)
                    .saturating_add(1);
                saved.payload.version = next_ver;
                store.hydrate_draft_from_db(None, Some(saved.payload));
                if let Some(chip) = saved.confirmed_slash {
                    confirmed_slash_commands.insert(None, chip);
                }
                return true;
            }
            return false;
        }

        if !current_owner.is_empty() && current_owner != next_workspace_id {
            let payload = store.draft_payload_for(None);
            let slash = confirmed_slash_commands.remove(&None);
            if Self::has_non_empty_content(&payload, slash.as_ref()) {
                self.stashed.insert(
                    current_owner,
                    StashedEmptyDraft {
                        payload,
                        confirmed_slash: slash,
                    },
                );
            } else {
                self.stashed.remove(&current_owner);
            }
            let ver = store.draft_version_for(None);
            let _ = store.clear_draft_if_version_matches(None, ver);
        }

        if let Some(mut saved) = self.stashed.remove(next_workspace_id) {
            let next_ver = store
                .draft_version_for(None)
                .max(saved.payload.version)
                .saturating_add(1);
            saved.payload.version = next_ver;
            store.hydrate_draft_from_db(None, Some(saved.payload));
            if let Some(chip) = saved.confirmed_slash {
                confirmed_slash_commands.insert(None, chip);
            }
        }

        self.owner_workspace_id = Some(next_workspace_id.to_string());
        true
    }
}

impl WorkbenchShell {
    /// Toggles the inline sidebar tree filter (`005` / B1), preserving pre-filter scroll position
    /// and never mixing results into the global `Ctrl+K` Command Palette.
    pub fn toggle_sidebar_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let vw = f32::from(window.viewport_size().width);
        let frame = super::view::shell_metrics(&self.layout, vw, 900.0);
        if self.sidebar_filter_open {
            self.close_sidebar_filter(window, cx);
        } else {
            if frame.sidebar_auto_collapsed {
                self.tree_overlay = true;
            } else {
                self.layout.ensure_sidebar_visible(vw);
            }
            self.sidebar_scroll_before_filter = Some(self.sidebar_scroll.offset());
            self.sidebar_filter_open = true;
            self.search_input.update(cx, |inp, cx| inp.focus(window, cx));
            cx.notify();
        }
    }

    pub fn close_sidebar_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let has_query = !self.search_input.read(cx).value().trim().is_empty();
        if has_query {
            self.search_input
                .update(cx, |inp, cx| inp.set_value("", window, cx));
            self.on_search_query_changed(String::new(), cx);
            return;
        }
        self.sidebar_filter_open = false;
        if let Some(prev_offset) = self.sidebar_scroll_before_filter.take() {
            self.sidebar_scroll.set_offset(prev_offset);
        }
        self.preferred_restore_focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    pub fn toggle_sidebar_inbox_filter(&mut self, cx: &mut Context<Self>) {
        self.store.filter.inbox_only = !self.store.filter.inbox_only;
        let q = self.store.filter.search_query.clone();
        self.on_search_query_changed(q, cx);
        cx.notify();
    }

    pub fn toggle_new_thread_menu(&mut self, cx: &mut Context<Self>) {
        self.workspace_quick_menu = None;
        self.header_more_menu_open = false;
        self.add_workspace_menu_open = false;
        self.composer_menu = None;
        self.thread_context_menu = None;
        self.workspace_context_menu = None;
        self.new_thread_menu_open = !self.new_thread_menu_open;
        cx.notify();
    }

    pub fn toggle_add_workspace_menu(&mut self, cx: &mut Context<Self>) {
        self.cold_start_ignition.interrupt();
        self.workspace_quick_menu = None;
        self.header_more_menu_open = false;
        self.new_thread_menu_open = false;
        self.composer_menu = None;
        self.thread_context_menu = None;
        self.workspace_context_menu = None;
        self.add_workspace_menu_open = !self.add_workspace_menu_open;
        cx.notify();
    }

    pub fn dismiss_add_workspace_menu(&mut self, cx: &mut Context<Self>) {
        if self.add_workspace_menu_open {
            self.add_workspace_menu_open = false;
            cx.notify();
        }
    }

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

    /// Opens the lightweight sidebar right-click context menu for `reference` (`M4-07`, `WO-018`).
    pub fn open_thread_context_menu(
        &mut self,
        reference: ThreadReference,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.composer_menu = None;
        self.new_thread_menu_open = false;
        self.add_workspace_menu_open = false;
        self.workspace_context_menu = None;
        let has_parent_thread = if reference.is_remote() {
            reference
                .host_id
                .as_deref()
                .and_then(|hid| {
                    self.store
                        .remote_host_states
                        .get(hid)
                        .and_then(|st| {
                            st.threads
                                .iter()
                                .find(|t| t.thread_id == reference.thread_id)
                        })
                        .or_else(|| {
                            self.store
                                .active_remote_thread
                                .as_ref()
                                .filter(|ar| {
                                    ar.host_id == hid
                                        && ar.summary.thread_id == reference.thread_id
                                })
                                .map(|ar| &ar.summary)
                        })
                })
                .and_then(|rt| rt.parent_thread_id.as_deref())
                .map(str::trim)
                .is_some_and(|pid| !pid.is_empty() && pid != reference.thread_id.as_str())
        } else {
            self.store
                .threads
                .iter()
                .find(|t| t.id == reference.thread_id)
                .and_then(|t| t.parent_thread_id.as_deref())
                .map(str::trim)
                .is_some_and(|pid| !pid.is_empty() && pid != reference.thread_id.as_str())
        };
        let unread_descendant_keys = self.collect_unread_descendant_keys(&reference, cx);
        self.thread_context_menu = Some(ThreadContextMenuState {
            reference,
            has_parent_thread,
            unread_descendant_keys,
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

    /// Returns the `UiPreferences` key (`local:<id>` / `remote:<host>:<id>`) of the currently
    /// displayed session, or `None` in empty/draft state (`WO-029`).
    pub(super) fn active_displayed_thread_pref_key(&self) -> Option<String> {
        if let Some(remote) = self.store.active_remote_thread.as_ref() {
            Some(crate::theme::remote_thread_pref_key(
                &remote.host_id,
                &remote.summary.thread_id,
            ))
        } else {
            self.store
                .active_thread_id
                .as_deref()
                .map(crate::theme::local_thread_pref_key)
        }
    }

    /// Returns `true` iff the user is actively viewing `pref_key` in the foreground (`WO-029`).
    pub(super) fn is_currently_viewing_pref_key(&self, pref_key: &str, cx: &gpui::App) -> bool {
        workbench_core::layout::is_viewing_thread(
            self.window_is_active,
            self.active_displayed_thread_pref_key().as_deref() == Some(pref_key),
            self.has_blocking_modal_overlay(cx),
        )
    }

    /// Records the finished turn outcome for `pref_key` and marks unread if the user is not
    /// actively viewing it in the foreground (`WO-029` T1/T2/T3/T4).
    pub(super) fn record_turn_finished_for_unread(
        &mut self,
        pref_key: String,
        outcome: crate::theme::TurnOutcome,
        cx: &mut Context<Self>,
    ) {
        self.last_turn_outcomes.insert(pref_key.clone(), outcome);
        if !self.is_currently_viewing_pref_key(&pref_key, cx) {
            crate::theme::set_thread_unread_preference(pref_key, outcome, cx);
        }
    }

    /// Clears unread state when the user switches into `pref_key` while the window is active (`WO-029` T5).
    pub(super) fn mark_thread_viewed_on_switch(&mut self, pref_key: &str, cx: &mut Context<Self>) {
        self.manual_unread_hold = None;
        if self.window_is_active && !self.has_blocking_modal_overlay(cx) {
            crate::theme::clear_thread_unread_preference(pref_key, cx);
        }
    }

    /// Auto-clears unread state on window focus regain unless held by manual「标为未读」(`WO-029` T6).
    pub(super) fn mark_active_thread_read_on_focus_regain(&mut self, cx: &mut Context<Self>) {
        if !self.window_is_active || self.has_blocking_modal_overlay(cx) {
            return;
        }
        if let Some(key) = self.active_displayed_thread_pref_key()
            && self.manual_unread_hold.as_deref() != Some(key.as_str())
        {
            crate::theme::clear_thread_unread_preference(&key, cx);
        }
    }

    fn infer_thread_last_outcome(&self, pref_key: &str) -> crate::theme::TurnOutcome {
        if let Some(local_id) = pref_key.strip_prefix("local:") {
            if self.store.threads.iter().any(|t| {
                t.id == local_id
                    && t.delegation_phase
                        == Some(workbench_core::delegation::DelegationPhase::Failed)
            }) {
                return crate::theme::TurnOutcome::Failed;
            }
        } else if let Some(rest) = pref_key.strip_prefix("remote:")
            && let Some((host_id, thread_id)) = rest.split_once(':')
            && self
                .store
                .remote_host_states
                .get(host_id)
                .is_some_and(|st| {
                    st.threads.iter().any(|t| {
                        t.thread_id == thread_id
                            && t.delegation_phase
                                == Some(workbench_core::delegation::DelegationPhase::Failed)
                    })
                })
        {
            return crate::theme::TurnOutcome::Failed;
        }
        crate::theme::TurnOutcome::Done
    }

    /// Collects all unread descendant pref keys beneath `reference` honoring `detached_threads` (`WO-029`).
    pub(super) fn collect_unread_descendant_keys(
        &self,
        reference: &ThreadReference,
        cx: &gpui::App,
    ) -> Vec<String> {
        let prefs = crate::theme::current_ui_preferences(cx);
        if prefs.unread_threads.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        if reference.is_remote() {
            let Some(host_id) = reference.host_id.as_deref() else {
                return out;
            };
            let Some(host_state) = self.store.remote_host_states.get(host_id) else {
                return out;
            };
            let mut stack = vec![reference.thread_id.as_str()];
            let mut visited = BTreeSet::new();
            visited.insert(reference.thread_id.as_str());
            while let Some(pid) = stack.pop() {
                for t in &host_state.threads {
                    if t.parent_thread_id.as_deref().map(str::trim) == Some(pid)
                        && !prefs
                            .detached_threads
                            .contains(&crate::theme::remote_thread_pref_key(host_id, &t.thread_id))
                        && visited.insert(t.thread_id.as_str())
                    {
                        let key = crate::theme::remote_thread_pref_key(host_id, &t.thread_id);
                        if prefs.unread_threads.contains_key(&key) {
                            out.push(key);
                        }
                        stack.push(t.thread_id.as_str());
                    }
                }
            }
        } else {
            let mut stack = vec![reference.thread_id.as_str()];
            let mut visited = BTreeSet::new();
            visited.insert(reference.thread_id.as_str());
            while let Some(pid) = stack.pop() {
                for t in &self.store.threads {
                    if t.parent_thread_id.as_deref().map(str::trim) == Some(pid)
                        && !prefs
                            .detached_threads
                            .contains(&crate::theme::local_thread_pref_key(&t.id))
                        && visited.insert(t.id.as_str())
                    {
                        let key = crate::theme::local_thread_pref_key(&t.id);
                        if prefs.unread_threads.contains_key(&key) {
                            out.push(key);
                        }
                        stack.push(t.id.as_str());
                    }
                }
            }
        }
        out
    }

    /// Manually toggles read / unread for a session from context menus without showing a toast (`WO-029` T7/T8).
    pub fn toggle_thread_unread_manual(&mut self, pref_key: String, cx: &mut Context<Self>) {
        self.thread_context_menu = None;
        let is_currently_unread = crate::theme::current_ui_preferences(cx)
            .thread_unread(&pref_key)
            .is_some();
        if is_currently_unread {
            crate::theme::clear_thread_unread_preference(&pref_key, cx);
            if self.manual_unread_hold.as_deref() == Some(pref_key.as_str()) {
                self.manual_unread_hold = None;
            }
        } else {
            let outcome = self
                .last_turn_outcomes
                .get(&pref_key)
                .copied()
                .unwrap_or_else(|| self.infer_thread_last_outcome(&pref_key));
            crate::theme::set_thread_unread_preference(pref_key.clone(), outcome, cx);
            if self.active_displayed_thread_pref_key().as_deref() == Some(pref_key.as_str()) {
                self.manual_unread_hold = Some(pref_key);
            }
        }
        cx.notify();
    }

    /// Batch-marks `keys` as read in one atomic write (`WO-029` T9).
    pub fn mark_threads_read(
        &mut self,
        keys: Vec<String>,
        show_toast: bool,
        cx: &mut Context<Self>,
    ) {
        self.thread_context_menu = None;
        if let Some(ref held) = self.manual_unread_hold
            && keys.iter().any(|k| k == held)
        {
            self.manual_unread_hold = None;
        }
        let removed = crate::theme::clear_threads_unread_preference(&keys, cx);
        if show_toast && removed > 0 {
            self.show_toast(
                crate::theme::ToastTone::Success,
                format!("已将 {removed} 个会话标为已读"),
                cx,
            );
        }
        cx.notify();
    }

    /// Mirrors persisted pinned thread keys and local session tab IDs from `UiPreferences` into
    /// `WorkbenchStore` so pagination and search refreshes never evict pinned sessions or open
    /// local top session tabs (`WO-018` / `WO-026` / `R-031`).
    pub(super) fn sync_pinned_threads_to_store(&mut self, cx: &gpui::App) {
        let prefs = crate::theme::current_ui_preferences(cx);
        let local_ids: BTreeSet<String> = prefs.pinned_local_thread_ids().into_iter().collect();
        let remote_keys = prefs.pinned_remote_thread_keys();
        let tab_local_ids: BTreeSet<String> =
            prefs.session_tab_local_thread_ids().into_iter().collect();
        self.store.set_pinned_sidebar_thread_ids(local_ids);
        self.store.set_pinned_remote_thread_keys(remote_keys);
        self.store.set_session_tab_local_thread_ids(tab_local_ids);
    }

    pub(super) fn sync_session_tabs_to_store(&mut self, cx: &gpui::App) {
        let tab_local_ids: BTreeSet<String> = crate::theme::current_ui_preferences(cx)
            .session_tab_local_thread_ids()
            .into_iter()
            .collect();
        self.store.set_session_tab_local_thread_ids(tab_local_ids);
    }

    /// Toggles sidebar pinned state for a local or remote thread key and persists immediately (`WO-018`).
    pub fn toggle_thread_pinned(&mut self, pref_key: String, cx: &mut Context<Self>) {
        self.thread_context_menu = None;
        let now_pinned = crate::theme::toggle_pinned_thread_preference(pref_key.clone(), cx);
        self.sync_pinned_threads_to_store(cx);
        if now_pinned
            && let Some(local_tid) = pref_key.strip_prefix("local:")
            && self.core_handle.is_some()
            && !self.store.threads.iter().any(|t| t.id == local_tid)
        {
            self.dispatch_core_command(UiCommand::HydratePinnedThreads {
                thread_ids: vec![local_tid.to_string()],
            });
        }
        self.show_toast(
            crate::theme::ToastTone::Success,
            if now_pinned {
                "已置顶会话"
            } else {
                "已取消置顶"
            },
            cx,
        );
    }

    /// Toggles sidebar detached state for a child thread key (local or remote) and persists immediately (`WO-018`).
    ///
    /// Never mutates underlying `delegation_requests` or `parent_thread_id` audit records.
    pub fn toggle_thread_detached(&mut self, pref_key: String, cx: &mut Context<Self>) {
        self.thread_context_menu = None;
        let now_detached = crate::theme::toggle_detached_thread_preference(pref_key.clone(), cx);
        if !now_detached {
            // WO-026 §5.6: reattaching a detached child merges its tab into its top-level ancestor.
            let detached = crate::theme::current_ui_preferences(cx).detached_threads;
            let ancestor_key =
                super::session_tabs::resolve_tab_root_key(&self.store, &pref_key, &detached);
            if ancestor_key != pref_key {
                crate::theme::replace_session_tab_preference(&pref_key, ancestor_key, cx);
                self.sync_session_tabs_to_store(cx);
            }
        }
        self.show_toast(
            crate::theme::ToastTone::Success,
            if now_detached {
                "已独立为顶级会话"
            } else {
                "已恢复归属父会话"
            },
            cx,
        );
    }

    // ── WO-026 Top Session Tabs Controller ──────────────────────────────────

    /// Switches between `Sidebar` and `Tabs` navigation mode (`WO-026`).
    ///
    /// Entering `Tabs` automatically collapses the left sidebar to the 56 DIP Rail and seeds
    /// initial tabs if empty; returning to `Sidebar` restores the sidebar open.
    pub fn apply_session_nav_mode(
        &mut self,
        mode: crate::theme::SessionNavMode,
        cx: &mut Context<Self>,
    ) {
        crate::theme::set_session_nav_mode_preference(mode, cx);
        self.session_tab_menu = None;
        match mode {
            crate::theme::SessionNavMode::Tabs => {
                self.layout.sidebar_user_open = false;
                self.tree_overlay = false;
                let prefs = crate::theme::current_ui_preferences(cx);
                if prefs.session_tabs.is_empty() {
                    let seeded = super::session_tabs::seed_initial_session_tabs(&self.store, &prefs);
                    let active = self.active_displayed_thread_pref_key().map(|k| {
                        super::session_tabs::resolve_tab_root_key(
                            &self.store,
                            &k,
                            &prefs.detached_threads,
                        )
                    });
                    crate::theme::seed_session_tabs_preference(seeded, active, cx);
                    self.sync_session_tabs_to_store(cx);
                } else if let Some(active_key) = self.active_displayed_thread_pref_key() {
                    let root_key = super::session_tabs::resolve_tab_root_key(
                        &self.store,
                        &active_key,
                        &prefs.detached_threads,
                    );
                    self.closed_this_run.remove(&root_key);
                    crate::theme::open_session_tab_preference(root_key.clone(), None, cx);
                    crate::theme::set_session_tab_active_preference(Some(root_key), cx);
                    self.sync_session_tabs_to_store(cx);
                }
            }
            crate::theme::SessionNavMode::Sidebar => {
                self.layout.sidebar_user_open = true;
                self.draft_tab_open = false;
            }
        }
        cx.notify();
    }

    pub fn toggle_session_nav_mode(&mut self, cx: &mut Context<Self>) {
        let cur = crate::theme::current_ui_preferences(cx).session_nav_mode;
        let next = match cur {
            crate::theme::SessionNavMode::Sidebar => crate::theme::SessionNavMode::Tabs,
            crate::theme::SessionNavMode::Tabs => crate::theme::SessionNavMode::Sidebar,
        };
        self.apply_session_nav_mode(next, cx);
        self.show_toast(
            crate::theme::ToastTone::Info,
            format!("活跃会话导航已切换为「{}」", next.label()),
            cx,
        );
    }

    /// Ensures the top-level ancestor of `raw_key` is open and active in `session_tabs`
    /// whenever the user opens a session in `Tabs` mode (`WO-026` §5.6).
    pub(super) fn on_session_tab_opened_key(&mut self, raw_key: &str, cx: &mut Context<Self>) {
        let prefs = crate::theme::current_ui_preferences(cx);
        if prefs.session_nav_mode != crate::theme::SessionNavMode::Tabs {
            return;
        }
        let root_key = super::session_tabs::resolve_tab_root_key(
            &self.store,
            raw_key,
            &prefs.detached_threads,
        );
        self.closed_this_run.remove(&root_key);
        self.draft_tab_open = false;
        crate::theme::open_session_tab_preference(root_key.clone(), None, cx);
        crate::theme::set_session_tab_active_preference(Some(root_key), cx);
        self.sync_session_tabs_to_store(cx);
    }

    /// Background event auto-add (idle->running / new pending): adds top-level ancestor in `Tabs`
    /// mode without stealing focus, strictly honoring `closed_this_run` (`WO-026` §5.6).
    pub(super) fn on_session_tab_background_activated(
        &mut self,
        raw_key: &str,
        cx: &mut Context<Self>,
    ) {
        let prefs = crate::theme::current_ui_preferences(cx);
        if prefs.session_nav_mode != crate::theme::SessionNavMode::Tabs {
            return;
        }
        let root_key = super::session_tabs::resolve_tab_root_key(
            &self.store,
            raw_key,
            &prefs.detached_threads,
        );
        if self.closed_this_run.contains(&root_key) {
            return;
        }
        crate::theme::open_session_tab_preference(root_key, None, cx);
        self.sync_session_tabs_to_store(cx);
    }

    /// Reconciles persisted tabs after initial store + cross-page SQLite hydration complete (`WO-026` / `R-031`).
    pub(super) fn reconcile_session_tabs_after_initial_load(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::theme::reconcile_session_tabs_preference(
            |prefs| super::session_tabs::reconcile_persisted_session_tabs(&self.store, prefs),
            cx,
        );
        self.sync_session_tabs_to_store(cx);
        // Restore active tab on startup when in Tabs mode and no thread is selected yet.
        let final_prefs = crate::theme::current_ui_preferences(cx);
        if final_prefs.session_nav_mode == crate::theme::SessionNavMode::Tabs
            && self.store.active_thread_id.is_none()
            && self.store.active_remote_thread.is_none()
            && let Some(active_tab) = final_prefs.session_tab_active.clone()
        {
            self.activate_session_tab_by_key(&active_tab, window, cx);
        }
    }

    pub fn displayed_session_tab_models(
        &self,
        cx: &gpui::App,
    ) -> Vec<super::session_tabs::SessionTabModel> {
        let prefs = crate::theme::current_ui_preferences(cx);
        super::session_tabs::build_session_tab_models(
            &self.store,
            &prefs,
            &self.last_turn_outcomes,
            self.draft_tab_open,
        )
    }

    pub fn activate_session_tab_by_key(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.session_tab_menu = None;
        if key == super::session_tabs::DRAFT_TAB_KEY {
            return;
        }
        if let Some(local_id) = key.strip_prefix("local:") {
            self.select_thread(local_id.to_string(), None, window, cx);
        } else if let Some(rest) = key.strip_prefix("remote:")
            && let Some((host_id, thread_id)) = rest.split_once(':')
        {
            let sw_id = self
                .store
                .remote_host_states
                .get(host_id)
                .and_then(|hs| hs.threads.iter().find(|t| t.thread_id == thread_id))
                .map(|t| t.shared_workspace_id.clone());
            self.open_remote_thread(host_id.to_string(), thread_id.to_string(), sw_id, window, cx);
        }
    }

    pub fn close_session_tab_by_key(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.session_tab_menu = None;
        let models = self.displayed_session_tab_models(cx);
        let displayed_keys: Vec<String> = models.iter().map(|m| m.key.clone()).collect();
        let was_active = models.iter().any(|m| m.key == key && m.is_active);
        let next_key =
            super::session_tabs::choose_next_active_tab_after_close(&displayed_keys, key);

        if key == super::session_tabs::DRAFT_TAB_KEY {
            self.draft_tab_open = false;
            if let Some(next) = next_key {
                self.activate_session_tab_by_key(&next, window, cx);
            } else {
                cx.notify();
            }
            return;
        }

        if let Some(prior_idx) = crate::theme::close_session_tab_preference(key, cx) {
            self.sync_session_tabs_to_store(cx);
            self.closed_this_run.insert(key.to_string());
            self.closed_tabs_stack.push((key.to_string(), prior_idx));
            if self.closed_tabs_stack.len() > super::session_tabs::CLOSED_TABS_UNDO_CAP {
                self.closed_tabs_stack.remove(0);
            }
            if was_active {
                if let Some(next) = next_key {
                    self.activate_session_tab_by_key(&next, window, cx);
                } else {
                    self.enter_empty_tabs_state(window, cx);
                }
            }
            self.show_toast_with_undo_tab("已关闭标签 · 会话仍在后台运行", cx);
        }
    }

    pub fn close_session_tabs_batch(
        &mut self,
        keys: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.session_tab_menu = None;
        if keys.is_empty() {
            return;
        }
        let models = self.displayed_session_tab_models(cx);
        let active_key = models
            .iter()
            .find(|m| m.is_active)
            .map(|m| m.key.clone());
        let active_being_closed = active_key
            .as_deref()
            .is_some_and(|ak| keys.iter().any(|k| k == ak));
        let remaining_first = models
            .iter()
            .find(|m| m.key != super::session_tabs::DRAFT_TAB_KEY && !keys.iter().any(|k| k == &m.key))
            .map(|m| m.key.clone());

        let removed = crate::theme::close_session_tabs_preference(&keys, cx);
        if removed.is_empty() {
            return;
        }
        self.sync_session_tabs_to_store(cx);
        let count = removed.len();
        for (k, pos) in removed {
            self.closed_this_run.insert(k.clone());
            self.closed_tabs_stack.push((k, pos));
            if self.closed_tabs_stack.len() > super::session_tabs::CLOSED_TABS_UNDO_CAP {
                self.closed_tabs_stack.remove(0);
            }
        }
        if active_being_closed {
            if let Some(next) = remaining_first {
                self.activate_session_tab_by_key(&next, window, cx);
            } else {
                self.enter_empty_tabs_state(window, cx);
            }
        }
        self.show_toast_with_undo_tab(
            format!("已关闭 {count} 个标签 · 会话仍在后台运行"),
            cx,
        );
    }

    fn enter_empty_tabs_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.store.active_remote_thread.is_some() && self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::CloseRemoteThread);
        }
        let ws = self.store.active_workspace_id.clone();
        let harness = self.resolved_default_harness_for(&ws, cx);
        self.store
            .start_new_thread_with_harness((!ws.is_empty()).then_some(ws.as_str()), harness);
        self.draft_tab_open = false;
        self.enter_new_session_harness(harness, true, cx);
        crate::remember_active_thread_id(cx, None);
        self.question_inputs.clear();
        self.question_textareas.clear();
        self.reset_transcript_for_thread_switch(None, window, cx);
        self.sync_composer_from_store_draft(window, cx);
        cx.notify();
    }

    pub fn undo_last_closed_session_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_toast(cx);
        let Some((key, _prior_idx)) = self.closed_tabs_stack.pop() else {
            return;
        };
        self.closed_this_run.remove(&key);
        crate::theme::open_session_tab_preference(key.clone(), None, cx);
        self.sync_session_tabs_to_store(cx);
        self.activate_session_tab_by_key(&key, window, cx);
    }

    pub fn toggle_session_tab_child_dropdown(
        &mut self,
        tab_key: String,
        anchor_x: f32,
        cx: &mut Context<Self>,
    ) {
        self.thread_context_menu = None;
        self.workspace_context_menu = None;
        self.composer_menu = None;
        if matches!(
            &self.session_tab_menu,
            Some(super::session_tabs::SessionTabMenuState::ChildDropdown { tab_key: k, .. }) if k == &tab_key
        ) {
            self.session_tab_menu = None;
        } else {
            let models = self.displayed_session_tab_models(cx);
            let selected_idx = models
                .iter()
                .find(|m| m.key == tab_key)
                .and_then(|m| m.children.iter().position(|c| c.is_active))
                .unwrap_or(0);
            self.session_tab_menu = Some(super::session_tabs::SessionTabMenuState::ChildDropdown {
                tab_key,
                anchor_x,
                selected_idx,
            });
        }
        cx.notify();
    }

    pub fn toggle_all_session_tabs_popover(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.thread_context_menu = None;
        self.workspace_context_menu = None;
        self.composer_menu = None;
        if matches!(
            self.session_tab_menu,
            Some(super::session_tabs::SessionTabMenuState::AllTabsPopover)
        ) {
            self.session_tab_menu = None;
        } else {
            self.all_tabs_search_input.update(cx, |inp, cx| {
                inp.set_value("", window, cx);
                inp.focus(window, cx);
            });
            self.session_tab_menu =
                Some(super::session_tabs::SessionTabMenuState::AllTabsPopover);
        }
        cx.notify();
    }

    pub fn open_session_tab_context_menu(
        &mut self,
        tab_key: String,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.thread_context_menu = None;
        self.workspace_context_menu = None;
        self.composer_menu = None;
        self.session_tab_menu = Some(super::session_tabs::SessionTabMenuState::TabContextMenu {
            tab_key,
            x: f32::from(position.x),
            y: f32::from(position.y),
        });
        cx.notify();
    }

    pub fn dismiss_session_tab_menu(&mut self, cx: &mut Context<Self>) {
        if self.session_tab_menu.take().is_some() {
            cx.notify();
        }
    }

    pub fn cycle_session_tab(&mut self, backward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let models = self.displayed_session_tab_models(cx);
        if models.len() < 2 {
            return;
        }
        let cur_idx = models.iter().position(|m| m.is_active).unwrap_or(0);
        let next_idx = if backward {
            (cur_idx + models.len() - 1) % models.len()
        } else {
            (cur_idx + 1) % models.len()
        };
        let target_key = models[next_idx].key.clone();
        self.activate_session_tab_by_key(&target_key, window, cx);
    }

    pub fn jump_to_session_tab_shortcut(
        &mut self,
        digit_1_to_9: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let models = self.displayed_session_tab_models(cx);
        if models.is_empty() {
            return;
        }
        let target_idx = if digit_1_to_9 == 9 {
            models.len() - 1
        } else {
            let idx = digit_1_to_9.saturating_sub(1);
            if idx >= models.len() {
                return;
            }
            idx
        };
        let target_key = models[target_idx].key.clone();
        self.activate_session_tab_by_key(&target_key, window, cx);
    }

    pub fn step_session_tab_child_dropdown(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(super::session_tabs::SessionTabMenuState::ChildDropdown {
            tab_key,
            selected_idx,
            ..
        }) = self.session_tab_menu.clone()
        else {
            return;
        };
        let models = self.displayed_session_tab_models(cx);
        let count = models
            .iter()
            .find(|m| m.key == tab_key)
            .map_or(0, |m| m.children.len());
        if count == 0 {
            return;
        }
        let next = ((selected_idx as isize + delta).rem_euclid(count as isize)) as usize;
        if let Some(super::session_tabs::SessionTabMenuState::ChildDropdown {
            selected_idx: idx_mut,
            ..
        }) = self.session_tab_menu.as_mut()
        {
            *idx_mut = next;
            cx.notify();
        }
    }

    pub fn accept_session_tab_child_dropdown(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(super::session_tabs::SessionTabMenuState::ChildDropdown {
            tab_key,
            selected_idx,
            ..
        }) = self.session_tab_menu.clone()
        else {
            return;
        };
        let models = self.displayed_session_tab_models(cx);
        let target = models
            .iter()
            .find(|m| m.key == tab_key)
            .and_then(|m| m.children.get(selected_idx))
            .cloned();
        self.session_tab_menu = None;
        if let Some(child) = target {
            if let Some(hid) = child.host_id {
                self.open_remote_thread(hid, child.thread_id, child.shared_workspace_id, window, cx);
            } else {
                self.select_thread(child.thread_id, None, window, cx);
            }
        } else {
            cx.notify();
        }
    }

    /// Removes (hides) a local workspace from the sidebar workspace list without deleting SQLite history (`WO-018`).
    pub fn hide_workspace_from_sidebar(&mut self, workspace_id: String, cx: &mut Context<Self>) {
        self.workspace_context_menu = None;
        let ws_name = self
            .store
            .workspace_by_id(&workspace_id)
            .map(|w| w.name.clone())
            .unwrap_or_else(|| workspace_id.clone());
        crate::theme::set_hidden_workspace_preference(workspace_id.clone(), true, cx);
        if self.store.active_workspace_id == workspace_id {
            let prefs = crate::theme::current_ui_preferences(cx);
            if let Some(next_ws) = self
                .store
                .workspaces
                .iter()
                .find(|w| !prefs.is_workspace_hidden(&w.id))
            {
                self.store.active_workspace_id = next_ws.id.clone();
            }
        }
        self.show_toast(
            crate::theme::ToastTone::Success,
            format!("已从侧栏移除「{ws_name}」（历史会话已保留，可重新添加目录恢复）"),
            cx,
        );
    }

    /// Ensures a newly added or selected local workspace is unhidden and expanded in the sidebar (`WO-018`).
    pub fn unhide_workspace_in_sidebar(&mut self, workspace_id: &str, cx: &mut Context<Self>) {
        crate::theme::set_hidden_workspace_preference(workspace_id.to_string(), false, cx);
        self.collapsed_workspaces.remove(workspace_id);
    }

    /// Opens the centered rename modal pre-filled with the target local thread's current title (`WO-007`).
    pub fn open_rename_thread_modal(
        &mut self,
        thread_id: String,
        current_title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.thread_context_menu = None;
        self.workspace_context_menu = None;
        self.pending_archive_confirm = None;
        self.archive_thread_confirm = None;
        let resolved_title = self
            .store
            .threads
            .iter()
            .find(|t| t.id == thread_id)
            .map(|t| t.title.clone())
            .unwrap_or(current_title);
        self.rename_thread_modal = Some(RenameThreadModalState {
            thread_id,
            original_title: resolved_title.clone(),
        });
        self.rename_thread_input.update(cx, |input, cx| {
            input.set_value(resolved_title, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub fn dismiss_rename_thread_modal(&mut self, cx: &mut Context<Self>) {
        if self.rename_thread_modal.take().is_some() {
            cx.notify();
        }
    }

    /// Confirms and persists the user's new thread title (`WO-007`).
    pub fn confirm_rename_thread(&mut self, cx: &mut Context<Self>) {
        let Some(modal) = self.rename_thread_modal.clone() else {
            return;
        };
        let raw_title = self.rename_thread_input.read(cx).value().to_string();
        let cleaned: String = raw_title
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            self.show_toast(crate::theme::ToastTone::Error, "会话标题不能为空", cx);
            return;
        }
        let final_title: String = trimmed.chars().take(160).collect();
        self.rename_thread_modal = None;
        if final_title == modal.original_title {
            cx.notify();
            return;
        }
        self.store
            .apply_thread_title_updated(&modal.thread_id, final_title.clone());
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::RenameThread {
                thread_id: modal.thread_id,
                title: final_title.clone(),
            });
        } else {
            crate::push_settings_event(
                crate::settings::SettingsEvent::ArchivedThreadsUpdated(
                    self.store.archived_threads.clone(),
                ),
                cx,
            );
        }
        self.show_toast(
            crate::theme::ToastTone::Success,
            format!("已重命名为「{final_title}」"),
            cx,
        );
    }

    /// Opens the mandatory secondary confirmation dialog before cascadingly archiving a thread (`WO-007`).
    ///
    /// In persistence-backed mode, queries SQLite via `UiCommand::CountThreadDescendants` first so
    /// the confirmation prompt always displays the authoritative active (`archived_at_ms IS NULL`)
    /// descendant count regardless of active sidebar filters or pagination (`B-1`).
    pub fn open_archive_thread_confirm(
        &mut self,
        thread_id: String,
        title: String,
        cx: &mut Context<Self>,
    ) {
        self.thread_context_menu = None;
        self.workspace_context_menu = None;
        self.rename_thread_modal = None;
        let resolved_title = self
            .store
            .threads
            .iter()
            .find(|t| t.id == thread_id)
            .map(|t| t.title.clone())
            .unwrap_or(title);
        if self.core_handle.is_some() {
            self.archive_thread_confirm = None;
            self.pending_archive_confirm = Some((thread_id.clone(), resolved_title));
            self.dispatch_core_command(UiCommand::CountThreadDescendants { thread_id });
            cx.notify();
            return;
        }
        let descendant_count = self.store.count_descendant_threads(&thread_id);
        self.pending_archive_confirm = None;
        self.archive_thread_confirm = Some(ArchiveThreadConfirmState {
            thread_id,
            title: resolved_title,
            descendant_count,
        });
        cx.notify();
    }

    pub fn dismiss_archive_thread_confirm(&mut self, cx: &mut Context<Self>) {
        let cleared_pending = self.pending_archive_confirm.take().is_some();
        let cleared_modal = self.archive_thread_confirm.take().is_some();
        if cleared_pending || cleared_modal {
            cx.notify();
        }
    }

    /// Executes cascade archive after explicit user confirmation (`WO-007`).
    pub fn confirm_archive_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(confirm) = self.archive_thread_confirm.take() else {
            return;
        };
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::ArchiveThread {
                thread_id: confirm.thread_id,
            });
            cx.notify();
            return;
        }
        let now = workbench_core::store::unix_epoch_ms();
        let (archived_ids, switched) = self.store.archive_thread_local(&confirm.thread_id, now);
        self.queued_messages.clear_threads(&archived_ids);
        let archived_keys: Vec<String> = archived_ids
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
        if switched {
            self.pending_history_anchor = None;
            self.pending_newer_history_thread = None;
            self.question_inputs.clear();
            self.question_textareas.clear();
            self.reset_transcript_for_thread_switch(None, window, cx);
            if self.is_new_session_draft() {
                let active_ws = self.store.active_workspace_id.clone();
                let harness = self.resolved_default_harness_for(&active_ws, cx);
                self.enter_new_session_harness(harness, true, cx);
            }
            self.ensure_question_inputs_for_active_thread(window, cx);
            self.sync_composer_from_store_draft(window, cx);
            self.sync_right_files_workspace_state(cx);
            crate::remember_active_thread_id(cx, self.store.active_thread_id.clone());
        } else {
            self.sync_composer_placeholder(window, cx);
        }
        crate::push_settings_event(
            crate::settings::SettingsEvent::ArchivedThreadsUpdated(
                self.store.archived_threads.clone(),
            ),
            cx,
        );
        let child_count = archived_ids.len().saturating_sub(1);
        let msg = if child_count > 0 {
            format!("已归档「{}」（含 {} 个子会话）", confirm.title, child_count)
        } else {
            format!("已归档「{}」", confirm.title)
        };
        self.show_toast(crate::theme::ToastTone::Success, msg, cx);
    }

    /// Opens an archived thread for inspection in the center sheet without returning it to the sidebar (`WO-007`).
    pub fn open_archived_thread(
        &mut self,
        thread_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cold_start_ignition.interrupt();
        self.pending_library_asset_jump = None;
        self.store.set_active_search_jump(None);
        self.composer_menu = None;
        self.flush_pending_draft_save();
        if self.store.active_remote_thread.is_some() && self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::CloseRemoteThread);
        }
        if !self.store.select_archived_thread_preview(&thread_id) {
            if self.core_handle.is_some() {
                self.store.active_thread_id = Some(thread_id.clone());
                self.store.active_remote_thread = None;
            } else {
                return;
            }
        }
        self.pending_history_anchor = None;
        self.pending_newer_history_thread = None;
        self.question_inputs.clear();
        self.question_textareas.clear();
        self.reset_transcript_for_thread_switch(None, window, cx);
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::SelectThread {
                thread_id,
                tail_limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
            });
        } else {
            self.ensure_question_inputs_for_active_thread(window, cx);
        }
        self.sync_composer_from_store_draft(window, cx);
        self.sync_right_files_workspace_state(cx);
        self.layout
            .close_drawer_if_narrow(f32::from(window.viewport_size().width));
        cx.notify();
    }

    /// Restores an archived thread locally when running in replay/demo mode (`WO-007`).
    pub fn unarchive_thread_local_from_settings(
        &mut self,
        thread_id: String,
        include_descendants: bool,
        cx: &mut Context<Self>,
    ) {
        let restored = self
            .store
            .unarchive_thread_local(&thread_id, include_descendants);
        if !restored.is_empty() {
            crate::push_settings_event(
                crate::settings::SettingsEvent::ArchivedThreadsUpdated(
                    self.store.archived_threads.clone(),
                ),
                cx,
            );
            cx.notify();
        }
    }

    pub fn toggle_new_thread_harness_menu(&mut self, cx: &mut Context<Self>) {
        self.composer_menu = None;
        self.add_workspace_menu_open = false;
        self.thread_context_menu = None;
        self.workspace_context_menu = None;
        self.new_thread_menu_open = !self.new_thread_menu_open;
        cx.notify();
    }

    pub fn dismiss_new_thread_harness_menu(&mut self, cx: &mut Context<Self>) {
        if self.new_thread_menu_open {
            self.new_thread_menu_open = false;
            cx.notify();
        }
    }

    pub fn toggle_needs_you_expanded(&mut self, cx: &mut Context<Self>) {
        self.needs_you_expanded = !self.needs_you_expanded;
        cx.notify();
    }

    pub fn toggle_workspace_collapsed(&mut self, workspace_id: String, cx: &mut Context<Self>) {
        if !self.collapsed_workspaces.remove(&workspace_id) {
            self.collapsed_workspaces.insert(workspace_id);
        }
        cx.notify();
    }

    /// Toggles per-workspace full-list expansion (`WO-112`).
    ///
    /// Expanding marks the workspace expanded and loads all remaining active threads for that
    /// workspace from SQLite in one background query; collapsing smoothly returns to the
    /// default 5-root preview.
    pub fn toggle_workspace_threads_expanded(
        &mut self,
        workspace_id: String,
        cx: &mut Context<Self>,
    ) {
        if self.expanded_workspace_threads.remove(&workspace_id) {
            self.loading_workspace_threads.remove(&workspace_id);
            self.workspace_threads_load_tasks.remove(&workspace_id);
            cx.notify();
            return;
        }
        self.expanded_workspace_threads.insert(workspace_id.clone());
        self.load_all_workspace_threads_from_db(workspace_id, cx);
        cx.notify();
    }

    pub(super) fn refresh_workspace_thread_counts(&mut self, cx: &mut Context<Self>) {
        let Some(db_path) = self.db_path.clone() else {
            return;
        };
        self.workspace_counts_refresh_task = Some(cx.spawn(async move |weak, cx| {
            let counts = cx
                .background_executor()
                .spawn(async move {
                    let db = WorkbenchDb::open_readonly(&db_path).ok()?;
                    db.count_active_threads_by_workspace().ok()
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.workspace_counts_refresh_task = None;
                if let Some(counts) = counts {
                    this.workspace_thread_counts = counts;
                    cx.notify();
                }
            });
        }));
    }

    pub(super) fn load_all_workspace_threads_from_db(
        &mut self,
        workspace_id: String,
        cx: &mut Context<Self>,
    ) {
        let Some(db_path) = self.db_path.clone() else {
            return;
        };
        if !self.loading_workspace_threads.insert(workspace_id.clone()) {
            return;
        }
        let ws_id_bg = workspace_id.clone();
        let ws_id_done = workspace_id.clone();
        let task = cx.spawn(async move |weak, cx| {
            let fetched = cx
                .background_executor()
                .spawn(async move {
                    let db = WorkbenchDb::open_readonly(&db_path).ok()?;
                    let now_ms = workbench_core::store::unix_epoch_ms();
                    let threads = db.load_workspace_active_threads(&ws_id_bg, now_ms).ok()?;
                    let counts = db.count_active_threads_by_workspace().ok();
                    Some((threads, counts))
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.loading_workspace_threads.remove(&ws_id_done);
                this.workspace_threads_load_tasks.remove(&ws_id_done);
                if let Some((threads, counts)) = fetched {
                    if let Some(counts) = counts {
                        this.workspace_thread_counts = counts;
                    }
                    merge_loaded_workspace_threads(&mut this.store, threads);
                }
                cx.notify();
            });
        });
        self.workspace_threads_load_tasks.insert(workspace_id, task);
    }

    pub(super) fn rehydrate_expanded_workspaces_if_needed(&mut self, cx: &mut Context<Self>) {
        if self.db_path.is_none()
            || !self.store.filter.search_query.trim().is_empty()
            || self.store.filter.inbox_only
            || self.expanded_workspace_threads.is_empty()
        {
            return;
        }
        let expanded: Vec<String> = self.expanded_workspace_threads.iter().cloned().collect();
        for ws_id in expanded {
            self.load_all_workspace_threads_from_db(ws_id, cx);
        }
    }

    pub fn toggle_inline_workspace_path_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.inline_workspace_path_open = !self.inline_workspace_path_open;
        if self.inline_workspace_path_open {
            self.workspace_path_input
                .update(cx, |input, cx| input.focus(window, cx));
        }
        cx.notify();
    }

    pub fn open_workspace_context_menu(
        &mut self,
        workspace_id: String,
        workspace_name: String,
        workspace_path: String,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.composer_menu = None;
        self.thread_context_menu = None;
        self.new_thread_menu_open = false;
        self.add_workspace_menu_open = false;
        self.workspace_context_menu = Some(WorkspaceContextMenuState {
            workspace_id,
            workspace_name,
            workspace_path,
            x: f32::from(position.x),
            y: f32::from(position.y),
        });
        cx.notify();
    }

    pub fn dismiss_workspace_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.workspace_context_menu.take().is_some() {
            cx.notify();
        }
    }

    pub(crate) fn launch_workspace(path: &str, terminal: bool) -> Result<&'static str, String> {
        if terminal {
            launch_system_terminal(path)
        } else {
            launch_system_folder(path)
        }
    }

    pub fn open_workspace_location(&mut self, path: &str, terminal: bool, cx: &mut Context<Self>) {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Err(err) = Self::launch_workspace(trimmed, terminal) {
            self.last_core_error = Some(err.clone());
            self.show_toast(crate::theme::ToastTone::Error, err, cx);
        }
    }

    /// Resolves the active local session directory (preferring managed Worktree over Workspace root).
    /// Returns `None` for remote peer threads so local shell actions never target an unrelated folder.
    pub fn active_session_local_path(&self) -> Option<String> {
        if self.store.active_remote_thread.is_some() {
            return None;
        }
        self.store
            .active_thread()
            .and_then(|t| self.store.thread_worktree_for(&t.id))
            .map(|wt| wt.path.clone())
            .or_else(|| {
                self.store
                    .active_thread_workspace()
                    .map(|ws| ws.path.clone())
            })
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
    }

    /// Opens an interactive system terminal rooted at the active local worktree or workspace (`WO-048 AC-3`).
    pub fn open_active_session_terminal(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.active_session_local_path() else {
            self.show_toast(
                crate::theme::ToastTone::Info,
                "当前会话没有可打开的本地工作区目录",
                cx,
            );
            return;
        };
        match launch_system_terminal(&path) {
            Ok(_) => {
                self.show_toast(
                    crate::theme::ToastTone::Success,
                    "已在当前工作区打开终端",
                    cx,
                );
            }
            Err(err) => {
                self.show_toast(
                    crate::theme::ToastTone::Error,
                    format!("打开终端失败：{err}"),
                    cx,
                );
            }
        }
    }

    /// Opens the OS file manager at the active local worktree or workspace (`WO-048 AC-3`).
    pub fn open_active_session_folder(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.active_session_local_path() else {
            self.show_toast(
                crate::theme::ToastTone::Info,
                "当前会话没有可打开的本地工作区目录",
                cx,
            );
            return;
        };
        match launch_system_folder(&path) {
            Ok(_) => {
                self.show_toast(
                    crate::theme::ToastTone::Success,
                    "已打开工作区文件夹",
                    cx,
                );
            }
            Err(err) => {
                self.show_toast(
                    crate::theme::ToastTone::Error,
                    format!("打开文件夹失败：{err}"),
                    cx,
                );
            }
        }
    }

    pub(super) fn resolved_default_harness_for(
        &self,
        workspace_id: &str,
        cx: &gpui::App,
    ) -> HarnessKind {
        let project_default = crate::project_default_harness_for(workspace_id, cx);
        let project_recent = (!workspace_id.is_empty())
            .then(|| {
                self.project_recent_harnesses
                    .get(workspace_id)
                    .copied()
                    .or_else(|| {
                        self.store
                            .threads
                            .iter()
                            .filter(|t| t.workspace_id == workspace_id)
                            .max_by_key(|t| t.updated_at_ms)
                            .map(|t| t.harness)
                    })
            })
            .flatten();
        let app_recent = self.app_recent_harness;
        let global_default = cx
            .has_global::<crate::theme::UiPreferencesState>()
            .then(|| crate::theme::current_ui_preferences(cx).default_harness);
        resolve_new_thread_harness(
            None,
            project_default,
            project_recent,
            app_recent,
            global_default,
        )
    }

    pub(super) fn reconcile_empty_draft_workspace_change(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.store.active_thread_id.is_none()
            && self.store.active_remote_thread.is_none()
            && self
                .empty_drafts
                .needs_reconcile(&self.store.active_workspace_id)
        {
            let target_ws = self.store.active_workspace_id.clone();
            if self.empty_drafts.switch_empty_workspace(
                &mut self.store,
                &mut self.confirmed_slash_commands,
                &target_ws,
                &target_ws,
            ) {
                self.pending_composer_draft_sync = true;
            }
        }
        if self.pending_composer_draft_sync {
            self.pending_composer_draft_sync = false;
            cx.spawn_in(window, async move |weak, cx| {
                let _ = weak.update_in(cx, |this, window, cx| {
                    this.sync_composer_from_store_draft(window, cx);
                    cx.notify();
                });
            })
            .detach();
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
            let remote_hosts_to_search: Vec<String> = match &self.sidebar_host_filter {
                crate::sidebar::SidebarHostFilter::Local => Vec::new(),
                crate::sidebar::SidebarHostFilter::Remote(host_id) => vec![host_id.clone()],
                crate::sidebar::SidebarHostFilter::All => self
                    .store
                    .paired_peers
                    .iter()
                    .filter(|p| !p.revoked)
                    .map(|p| p.host_id.clone())
                    .collect(),
            };
            self.search_debounce_task = Some(cx.spawn(async move |weak, cx| {
                cx.background_executor().timer(SEARCH_QUERY_DEBOUNCE).await;
                let _ = weak.update(cx, |this, _| {
                    this.sidebar_search_awaiting_result = true;
                    this.dispatch_core_command(UiCommand::SearchThreads {
                        query: query.clone(),
                        inbox_only,
                        page: 0,
                        page_size: DEFAULT_THREAD_SEARCH_PAGE_SIZE,
                    });
                    // Re-query remote hosts visible in the active host filter tab (never in Local tab).
                    let trimmed = query.trim();
                    let remote_search = (!trimmed.is_empty()).then(|| trimmed.to_string());
                    for host_id in remote_hosts_to_search {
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

    pub(super) fn dispatch_search_now(&mut self, page: usize) {
        self.search_debounce_task = None;
        if self.core_handle.is_some() {
            let query = self.store.filter.search_query.clone();
            let inbox_only = self.store.filter.inbox_only;
            self.sidebar_search_awaiting_result = true;
            self.dispatch_core_command(UiCommand::SearchThreads {
                query,
                inbox_only,
                page,
                page_size: DEFAULT_THREAD_SEARCH_PAGE_SIZE,
            });
        }
    }

    #[allow(dead_code)]
    pub fn load_more_search_results(&mut self, cx: &mut Context<Self>) {
        if self.core_handle.is_some() && self.store.search_has_more {
            let next_page = self.store.search_page.saturating_add(1);
            self.dispatch_search_now(next_page);
            cx.notify();
        }
    }

    /// Reveals the in-place directory picker / manual path input inside the permanent sidebar
    /// workspace tree without switching tabs or popping open the Settings window (`V4-17`).
    pub fn open_projects_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let vw = f32::from(window.viewport_size().width);
        self.layout.ensure_sidebar_visible(vw);
        self.store.set_nav_tab(SidebarNavTab::Threads);
        self.layout.set_sidebar_nav(SidebarNavTab::Threads);
        self.peer_host_groups.local_collapsed = false;
        self.inline_workspace_path_open = true;
        self.workspace_path_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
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
        self.cold_start_ignition.interrupt();
        self.composer_menu = None;
        self.new_thread_menu_open = false;
        self.add_workspace_menu_open = false;
        self.workspace_context_menu = None;
        self.thread_context_menu = None;
        self.flush_pending_draft_save();
        if self.store.active_remote_thread.is_some() && self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::CloseRemoteThread);
        }
        let prev_ws_id = self.store.active_workspace_id.clone();
        let target_ws_id = workspace_id
            .as_deref()
            .filter(|s| !s.is_empty() && self.store.workspace_by_id(s).is_some())
            .unwrap_or(&self.store.active_workspace_id)
            .to_string();
        if self.empty_drafts.switch_empty_workspace(
            &mut self.store,
            &mut self.confirmed_slash_commands,
            &prev_ws_id,
            &target_ws_id,
        ) && self.core_handle.is_some()
        {
            let payload = self.store.draft_payload_for(None);
            self.dispatch_core_command(UiCommand::SaveDraft { payload });
        }
        let harness = self.resolved_default_harness_for(&target_ws_id, cx);
        self.store
            .start_new_thread_with_harness(workspace_id.as_deref(), harness);
        self.draft_tab_open = true;
        self.enter_new_session_harness(harness, true, cx);
        crate::remember_active_thread_id(cx, None);
        self.question_inputs.clear();
        self.question_textareas.clear();
        self.reset_transcript_for_thread_switch(None, window, cx);
        self.layout
            .close_drawer_if_narrow(f32::from(window.viewport_size().width));
        self.layout.set_sidebar_nav(self.store.nav_tab);
        self.sync_composer_from_store_draft(window, cx);
        if !self.is_one_shot_automation {
            self.ensure_slash_sources_loaded(cx);
        }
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
        self.cold_start_ignition.interrupt();
        self.composer_menu = None;
        self.new_thread_menu_open = false;
        self.add_workspace_menu_open = false;
        self.workspace_context_menu = None;
        self.thread_context_menu = None;
        self.flush_pending_draft_save();
        if self.store.active_remote_thread.is_some() && self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::CloseRemoteThread);
        }
        let prev_ws_id = self.store.active_workspace_id.clone();
        let target_ws_id = workspace_id
            .as_deref()
            .filter(|s| !s.is_empty() && self.store.workspace_by_id(s).is_some())
            .unwrap_or(&self.store.active_workspace_id)
            .to_string();
        if self.empty_drafts.switch_empty_workspace(
            &mut self.store,
            &mut self.confirmed_slash_commands,
            &prev_ws_id,
            &target_ws_id,
        ) && self.core_handle.is_some()
        {
            let payload = self.store.draft_payload_for(None);
            self.dispatch_core_command(UiCommand::SaveDraft { payload });
        }
        self.app_recent_harness = Some(harness);
        if !target_ws_id.is_empty() {
            self.project_recent_harnesses
                .insert(target_ws_id, harness);
        }
        self.store
            .start_new_thread_with_harness(workspace_id.as_deref(), harness);
        self.draft_tab_open = true;
        self.enter_new_session_harness(harness, true, cx);
        crate::remember_active_thread_id(cx, None);
        self.question_inputs.clear();
        self.question_textareas.clear();
        self.reset_transcript_for_thread_switch(None, window, cx);
        self.layout
            .close_drawer_if_narrow(f32::from(window.viewport_size().width));
        self.layout.set_sidebar_nav(self.store.nav_tab);
        self.sync_composer_from_store_draft(window, cx);
        if !self.is_one_shot_automation {
            self.ensure_slash_sources_loaded(cx);
        }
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
        if let Some(iid) = focus_interaction_id.as_deref()
            && self.focus_inspector_target(None, None, &thread_id, iid, window, cx)
        {
            return;
        }
        self.cold_start_ignition.interrupt();
        self.pending_library_asset_jump = None;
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
                self.pending_newer_history_thread = None;
                self.question_inputs.clear();
                self.question_textareas.clear();
                let focused_id = self.store.focused_interaction_id.clone();
                self.reset_transcript_for_thread_switch(focused_id.as_deref(), window, cx);
                if self.core_handle.is_some() {
                    if !WorkbenchStore::is_optimistic_thread_id(&thread_id) {
                        self.dispatch_core_command(UiCommand::SelectThread {
                            thread_id: thread_id.clone(),
                            tail_limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
                        });
                    }
                } else {
                    self.ensure_question_inputs_for_active_thread(window, cx);
                }
            }
            self.sync_composer_from_store_draft(window, cx);
            if !same_thread && self.store.bili_config().enabled {
                self.maybe_refresh_bili_on_demand(false, cx);
            }
            self.layout
                .close_drawer_if_narrow(f32::from(window.viewport_size().width));
            crate::remember_active_thread_id(cx, self.store.active_thread_id.clone());
            let local_key = crate::theme::local_thread_pref_key(&thread_id);
            self.mark_thread_viewed_on_switch(&local_key, cx);
            self.on_session_tab_opened_key(&local_key, cx);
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
        let query = self.store.filter.search_query.clone();
        self.select_thread_at_search_hit_with_query(thread_id, hit, query, window, cx);
    }

    pub fn select_thread_at_search_hit_with_query(
        &mut self,
        thread_id: String,
        hit: TranscriptSearchHit,
        query: String,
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
            query,
            source_highlight: hit.source_highlight,
        };
        if self.store.select_thread(&thread_id, None) {
            self.store.set_active_search_jump(Some(jump_target));
            let same_thread = !was_remote && prev_thread_id.as_deref() == Some(thread_id.as_str());
            if same_thread && self.reveal_active_search_jump_target(cx) {
                self.sync_composer_from_store_draft(window, cx);
                crate::remember_active_thread_id(cx, self.store.active_thread_id.clone());
                let local_key = crate::theme::local_thread_pref_key(&thread_id);
                self.mark_thread_viewed_on_switch(&local_key, cx);
                self.on_session_tab_opened_key(&local_key, cx);
                cx.notify();
                return;
            }

            self.pending_history_anchor = None;
            self.pending_newer_history_thread = None;
            self.question_inputs.clear();
            self.question_textareas.clear();
            self.reset_transcript_for_thread_switch(None, window, cx);
            if self.core_handle.is_some() {
                if !WorkbenchStore::is_optimistic_thread_id(&thread_id) {
                    self.dispatch_core_command(UiCommand::SelectThreadAtSeq {
                        thread_id: thread_id.clone(),
                        target_seq: hit.item_seq,
                        tail_limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
                    });
                }
            } else {
                self.ensure_question_inputs_for_active_thread(window, cx);
                let _ = self.reveal_active_search_jump_target(cx);
            }
            self.sync_composer_from_store_draft(window, cx);
            if !same_thread && self.store.bili_config().enabled {
                self.maybe_refresh_bili_on_demand(false, cx);
            }
            self.layout
                .close_drawer_if_narrow(f32::from(window.viewport_size().width));
            crate::remember_active_thread_id(cx, self.store.active_thread_id.clone());
            let local_key = crate::theme::local_thread_pref_key(&thread_id);
            self.mark_thread_viewed_on_switch(&local_key, cx);
            self.on_session_tab_opened_key(&local_key, cx);
            cx.notify();
        }
    }

    /// Navigates from a Library file row or media card to the source thread and latest reply/item
    /// that generated or referenced the asset (`WO-030`).
    ///
    /// Handles both same-thread immediate scroll/highlight (with automatic tool-group expansion and
    /// on-demand older history loading) and cross-thread local/remote thread switching.
    pub fn jump_to_library_asset_source(
        &mut self,
        source: AssetSourceLocation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cold_start_ignition.interrupt();
        self.composer_menu = None;
        self.thread_context_menu = None;

        match resolve_library_asset_jump_plan(&self.store, self.core_handle.is_some(), &source) {
            LibraryAssetJumpPlan::RevealInActiveThread {
                thread_id,
                item_id,
                item_seq,
                ..
            } => {
                let prev_row_ix = self.store.resolve_active_search_jump_index();
                self.pending_library_asset_jump = None;
                self.store.set_active_search_jump(Some(SearchJumpTarget {
                    thread_id,
                    item_seq: item_seq.unwrap_or(0),
                    item_id,
                    query: String::new(),
                    source_highlight: None,
                }));
                if let (Some(prev_ix), Some(thread)) =
                    (prev_row_ix, self.store.active_display_thread())
                {
                    self.transcript
                        .remeasure_transcript_item_in_thread(thread, prev_ix);
                }
                let _ = self.reveal_active_search_jump_target(cx);
                cx.notify();
            }
            LibraryAssetJumpPlan::FocusActiveThread { .. } => {
                self.pending_library_asset_jump = None;
                let has_more = self
                    .store
                    .active_display_thread()
                    .is_some_and(|t| t.has_more_history());
                let msg = if has_more {
                    "已位于该文件所属会话（对应变更记录位于更早历史中）"
                } else {
                    "已位于该文件所属会话"
                };
                self.show_toast(crate::theme::ToastTone::Info, msg, cx);
                cx.notify();
            }
            LibraryAssetJumpPlan::LoadEarlierInActiveLocalThread {
                thread_id,
                item_id,
                target_seq,
                before_seq,
            } => {
                self.pending_history_anchor = None;
                self.pending_newer_history_thread = None;
                self.pending_library_asset_jump = Some(PendingLibraryAssetJump {
                    host_id: None,
                    thread_id: thread_id.clone(),
                    item_id: Some(item_id.clone()),
                });
                self.store.set_active_search_jump(Some(SearchJumpTarget {
                    thread_id: thread_id.clone(),
                    item_seq: target_seq,
                    item_id,
                    query: String::new(),
                    source_highlight: None,
                }));
                self.dispatch_core_command(UiCommand::LoadTranscriptUntilSeq {
                    thread_id,
                    target_seq,
                    before_seq,
                });
                cx.notify();
            }
            LibraryAssetJumpPlan::LoadInMemoryHistoryInActiveThread {
                thread_id,
                item_id,
                item_seq,
            } => {
                self.pending_library_asset_jump = None;
                let prepended = self
                    .store
                    .load_earlier_history_until_item(&thread_id, &item_id);
                if prepended > 0
                    && let Some(thread) = self.store.active_display_thread()
                {
                    self.transcript
                        .apply_history_prepend(thread, prepended, None);
                }
                self.store.set_active_search_jump(Some(SearchJumpTarget {
                    thread_id,
                    item_seq: item_seq.unwrap_or(0),
                    item_id,
                    query: String::new(),
                    source_highlight: None,
                }));
                if !self.reveal_active_search_jump_target(cx) {
                    self.show_toast(
                        crate::theme::ToastTone::Warning,
                        "当前会话中未找到该文件对应的回复位置",
                        cx,
                    );
                }
                cx.notify();
            }
            LibraryAssetJumpPlan::SwitchLocalThread {
                thread_id,
                item_id,
                item_seq,
            } => {
                self.flush_pending_draft_save();
                let was_remote = self.store.active_remote_thread.is_some();
                if was_remote && self.core_handle.is_some() {
                    self.dispatch_core_command(UiCommand::CloseRemoteThread);
                }
                let switched = self.store.select_thread(&thread_id, None);
                if !switched {
                    if self.core_handle.is_some() {
                        self.store.active_remote_thread = None;
                        self.store.active_thread_id = Some(thread_id.clone());
                    } else {
                        self.show_toast(
                            crate::theme::ToastTone::Warning,
                            "对应会话已不存在",
                            cx,
                        );
                        return;
                    }
                }
                self.pending_history_anchor = None;
                self.pending_newer_history_thread = None;
                self.question_inputs.clear();
                self.question_textareas.clear();
                self.store.set_active_search_jump(item_id.as_ref().map(|iid| {
                    SearchJumpTarget {
                        thread_id: thread_id.clone(),
                        item_seq: item_seq.unwrap_or(0),
                        item_id: iid.clone(),
                        query: String::new(),
                        source_highlight: None,
                    }
                }));
                self.reset_transcript_for_thread_switch(None, window, cx);
                if self.core_handle.is_some() {
                    if !WorkbenchStore::is_optimistic_thread_id(&thread_id) {
                        if let Some(seq) = item_seq.filter(|&s| s > 0) {
                            self.dispatch_core_command(UiCommand::SelectThreadAtSeq {
                                thread_id,
                                target_seq: seq,
                                tail_limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
                            });
                        } else {
                            self.dispatch_core_command(UiCommand::SelectThread {
                                thread_id,
                                tail_limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
                            });
                        }
                    }
                } else {
                    self.ensure_question_inputs_for_active_thread(window, cx);
                    if let Some(ref iid) = item_id
                        && !self.reveal_active_search_jump_target(cx)
                    {
                        let prepended = self
                            .store
                            .load_earlier_history_until_item(&thread_id, iid);
                        if prepended > 0
                            && let Some(thread) = self.store.active_display_thread()
                        {
                            self.transcript
                                .apply_history_prepend(thread, prepended, None);
                        }
                        let _ = self.reveal_active_search_jump_target(cx);
                    }
                }
                self.sync_composer_from_store_draft(window, cx);
                self.layout
                    .close_drawer_if_narrow(f32::from(window.viewport_size().width));
                crate::remember_active_thread_id(cx, self.store.active_thread_id.clone());
                cx.notify();
            }
            LibraryAssetJumpPlan::OpenRemoteThread {
                host_id,
                thread_id,
                shared_workspace_id,
                item_id,
                item_seq,
            } => {
                self.pending_library_asset_jump = Some(PendingLibraryAssetJump {
                    host_id: Some(host_id.clone()),
                    thread_id: thread_id.clone(),
                    item_id: item_id.clone(),
                });
                self.store.set_active_search_jump(item_id.map(|iid| SearchJumpTarget {
                    thread_id: thread_id.clone(),
                    item_seq: item_seq.unwrap_or(0),
                    item_id: iid,
                    query: String::new(),
                    source_highlight: None,
                }));
                self.open_remote_thread(host_id, thread_id, shared_workspace_id, window, cx);
            }
            LibraryAssetJumpPlan::Unavailable(message) => {
                self.show_toast(crate::theme::ToastTone::Warning, message, cx);
            }
        }
    }

    pub fn select_workspace_with_window(
        &mut self,
        workspace_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_workspace(workspace_id, cx);
        if self.is_new_session_draft() {
            self.pending_composer_draft_sync = false;
            self.sync_composer_from_store_draft(window, cx);
        }
    }

    pub fn select_workspace(&mut self, workspace_id: String, cx: &mut Context<Self>) {
        self.cold_start_ignition.interrupt();
        self.new_thread_menu_open = false;
        self.add_workspace_menu_open = false;
        self.workspace_context_menu = None;
        let prev_ws_id = self.store.active_workspace_id.clone();
        let workspace_path = self
            .store
            .workspace_by_id(&workspace_id)
            .map(|w| w.path.clone());
        let was_remote_new_draft = self.store.remote_new_thread_draft.is_some();
        let is_empty_state = self.is_new_session_draft();
        if is_empty_state || was_remote_new_draft {
            self.flush_pending_draft_save();
        }
        if self.store.select_workspace(&workspace_id) {
            self.unhide_workspace_in_sidebar(&workspace_id, cx);
            let draft_swapped = self.empty_drafts.switch_empty_workspace(
                &mut self.store,
                &mut self.confirmed_slash_commands,
                &prev_ws_id,
                &workspace_id,
            );
            if was_remote_new_draft {
                self.pending_composer_draft_sync = true;
            }
            if is_empty_state {
                if draft_swapped {
                    if self.core_handle.is_some() {
                        let payload = self.store.draft_payload_for(None);
                        self.dispatch_core_command(UiCommand::SaveDraft { payload });
                    }
                    self.pending_composer_draft_sync = true;
                }
                let harness = self.resolved_default_harness_for(&workspace_id, cx);
                self.enter_new_session_harness(harness, false, cx);
            }
            self.sync_right_files_workspace_state(cx);
            if !self.is_one_shot_automation {
                self.ensure_slash_sources_loaded(cx);
            }
            if self.core_handle.is_some() {
                if workbench_core::model::is_uncategorized_workspace_id(&workspace_id) {
                    self.dispatch_core_command(UiCommand::OpenUncategorizedWorkspace);
                } else if let Some(path) = workspace_path {
                    // Persist `last_active_at_ms` in SQLite so the switched project stays pinned on top.
                    self.dispatch_core_command(UiCommand::OpenWorkspace { path });
                }
            }
            cx.notify();
        }
    }

    /// Activates the built-in「未分类」default workspace and enters the empty-state new-session
    /// composer so the next message starts a session inside「未分类」(`WO-113`).
    pub fn select_uncategorized_workspace(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cold_start_ignition.interrupt();
        self.add_workspace_menu_open = false;
        self.new_thread_menu_open = false;
        self.workspace_quick_menu = None;
        self.header_more_menu_open = false;
        self.composer_menu = None;
        self.thread_context_menu = None;
        self.workspace_context_menu = None;
        self.flush_pending_draft_save();

        let was_viewing_thread = self.store.active_thread_id.is_some()
            || self.store.is_remote_composer_target()
            || self.store.viewing_archived_thread.is_some();
        if was_viewing_thread {
            if self.store.active_remote_thread.is_some() && self.core_handle.is_some() {
                self.dispatch_core_command(UiCommand::CloseRemoteThread);
            }
            self.store.start_new_thread(None);
            self.draft_tab_open = true;
            crate::remember_active_thread_id(cx, None);
            self.question_inputs.clear();
            self.question_textareas.clear();
            self.reset_transcript_for_thread_switch(None, window, cx);
            self.layout
                .close_drawer_if_narrow(f32::from(window.viewport_size().width));
            self.layout.set_sidebar_nav(self.store.nav_tab);
        }

        if self.core_handle.is_some() {
            if was_viewing_thread {
                let harness = self.resolved_default_harness_for(
                    workbench_core::model::UNCATEGORIZED_WORKSPACE_ID,
                    cx,
                );
                self.enter_new_session_harness(harness, true, cx);
                self.sync_composer_from_store_draft(window, cx);
            }
            self.dispatch_core_command(UiCommand::OpenUncategorizedWorkspace);
            self.composer_textarea
                .update(cx, |textarea, cx| textarea.focus(window, cx));
            cx.notify();
            return;
        }

        let prev_ws_id = self.store.active_workspace_id.clone();
        let ws_id = self.store.open_uncategorized_workspace();
        self.unhide_workspace_in_sidebar(&ws_id, cx);
        let draft_swapped = self.empty_drafts.switch_empty_workspace(
            &mut self.store,
            &mut self.confirmed_slash_commands,
            &prev_ws_id,
            &ws_id,
        );
        if draft_swapped || was_viewing_thread {
            self.sync_composer_from_store_draft(window, cx);
        }
        let harness = self.resolved_default_harness_for(&ws_id, cx);
        self.enter_new_session_harness(harness, was_viewing_thread, cx);
        self.sync_right_files_workspace_state(cx);
        if !self.is_one_shot_automation {
            self.ensure_slash_sources_loaded(cx);
        }
        self.composer_textarea
            .update(cx, |textarea, cx| textarea.focus(window, cx));
        cx.notify();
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
        let is_empty_state = self.is_new_session_draft();
        if is_empty_state {
            self.flush_pending_draft_save();
        }
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::OpenWorkspace { path: raw });
            self.workspace_path_input
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.inline_workspace_path_open = false;
            cx.notify();
            return;
        }
        let prev_ws_id = self.store.active_workspace_id.clone();
        if let Some(new_ws_id) = self.store.open_local_workspace(&raw) {
            self.unhide_workspace_in_sidebar(&new_ws_id, cx);
            if self.empty_drafts.switch_empty_workspace(
                &mut self.store,
                &mut self.confirmed_slash_commands,
                &prev_ws_id,
                &new_ws_id,
            ) && is_empty_state
            {
                self.sync_composer_from_store_draft(window, cx);
            }
            if is_empty_state {
                let harness = self.resolved_default_harness_for(&new_ws_id, cx);
                self.enter_new_session_harness(harness, false, cx);
            }
            self.sync_right_files_workspace_state(cx);
            if !self.is_one_shot_automation {
                self.ensure_slash_sources_loaded(cx);
            }
            self.workspace_path_input
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.inline_workspace_path_open = false;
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
            if self.core_handle.is_some() && !self.forking_in_progress {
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
            match super::try_begin_async_fork(&mut self.forking_in_progress) {
                Ok(toast_msg) => {
                    self.last_core_error = None;
                    if let Err(err) = self.try_dispatch_core_command(UiCommand::ForkThread {
                        source_thread_id,
                        fork_from_item_seq,
                        fork_from_item_id,
                        remote_host_id: None,
                    }) {
                        self.forking_in_progress = false;
                        self.show_toast(
                            crate::theme::ToastTone::Error,
                            format!("分叉失败：{err}"),
                            cx,
                        );
                    } else {
                        self.show_toast(crate::theme::ToastTone::Info, toast_msg, cx);
                    }
                    cx.notify();
                    return;
                }
                Err(busy_msg) => {
                    self.show_toast(crate::theme::ToastTone::Info, busy_msg, cx);
                    cx.notify();
                    return;
                }
            }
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
        self.pending_newer_history_thread = None;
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
        }
        self.sync_composer_from_store_draft(window, cx);
        self.sync_right_files_workspace_state(cx);
        crate::remember_active_thread_id(cx, self.store.active_thread_id.clone());
        cx.notify();
    }

    // -------------------------------------------------------------------------
    // V4-07: Independent `Ctrl+K` quick-search & `>` application command palette
    // -------------------------------------------------------------------------

    pub fn toggle_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.palette.open {
            self.close_command_palette(true, window, cx);
        } else {
            self.open_command_palette(window, cx);
        }
    }

    pub fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cold_start_ignition.interrupt();
        self.palette_open_gen = self.palette_open_gen.saturating_add(1);
        self.composer_menu = None;
        self.header_more_menu_open = false;
        self.workspace_quick_menu = None;
        self.new_thread_menu_open = false;
        self.add_workspace_menu_open = false;
        self.workspace_context_menu = None;
        self.thread_context_menu = None;
        self.annotation_popover = None;
        self.palette_search_task = None;

        self.palette.saved_focus = window.focused(cx).map(|h| h.downgrade());
        self.palette.saved_sidebar_scroll = Some(self.sidebar_scroll.offset());
        self.palette.open = true;
        self.palette.query.clear();
        self.palette.selected_index = 0;
        self.palette.scroll_to_selected = true;
        self.palette.seed_from_store(&self.store);

        self.palette_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus(window, cx);
        });

        // When sidebar currently holds an active filter, `self.store.threads` only holds filtered
        // rows; fetch unfiltered local recent threads exclusively for the palette without touching
        // `self.store`.
        if self.core_handle.is_some() && self.store.filter.is_active() {
            self.palette.awaiting_query = Some(String::new());
            self.dispatch_core_command(UiCommand::SearchThreads {
                query: String::new(),
                inbox_only: false,
                page: 0,
                page_size: super::palette::PALETTE_SEARCH_PAGE_SIZE,
            });
        } else {
            self.palette.awaiting_query = None;
        }
        cx.notify();
    }

    pub fn close_command_palette(
        &mut self,
        restore_focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.palette.open {
            return;
        }
        self.palette.open = false;
        self.palette.awaiting_query = None;
        self.palette_search_task = None;

        if let Some(saved_scroll) = self.palette.saved_sidebar_scroll.take() {
            self.sidebar_scroll.set_offset(saved_scroll);
        }
        let saved_focus = self.palette.saved_focus.take();
        if restore_focus {
            if let Some(handle) = saved_focus.and_then(|weak| weak.upgrade()) {
                window.focus(&handle, cx);
            } else {
                let fallback = self.preferred_restore_focus_handle(cx);
                window.focus(&fallback, cx);
            }
        }
        cx.notify();
    }

    pub(super) fn on_palette_query_changed(
        &mut self,
        raw_query: String,
        cx: &mut Context<Self>,
    ) {
        self.palette.query = raw_query.clone();
        self.palette.selected_index = 0;
        self.palette.scroll_to_selected = true;

        match super::palette::plan_palette_query_change(&raw_query) {
            super::palette::PaletteQueryDispatchPlan::CommandMode { .. } => {
                // `>` prefix: strictly local command mode; cancel any pending local search and
                // NEVER touch SQLite search or remote hosts.
                self.palette_search_task = None;
                self.palette.awaiting_query = None;
                cx.notify();
            }
            super::palette::PaletteQueryDispatchPlan::LocalSearch { query } => {
                if self.core_handle.is_some() {
                    if query.trim().is_empty() && !self.store.filter.is_active() {
                        self.palette_search_task = None;
                        self.palette.awaiting_query = None;
                        self.palette.seed_from_store(&self.store);
                        cx.notify();
                        return;
                    }
                    let target_query = query.clone();
                    self.palette.awaiting_query = Some(target_query.clone());
                    self.palette_search_task = Some(cx.spawn(async move |weak, cx| {
                        cx.background_executor().timer(SEARCH_QUERY_DEBOUNCE).await;
                        let _ = weak.update(cx, |this, _| {
                            if !this.palette.open
                                || super::palette::is_palette_command_mode(&this.palette.query)
                            {
                                return;
                            }
                            this.palette.awaiting_query = Some(target_query.clone());
                            this.dispatch_core_command(UiCommand::SearchThreads {
                                query: target_query,
                                inbox_only: false,
                                page: 0,
                                page_size: super::palette::PALETTE_SEARCH_PAGE_SIZE,
                            });
                        });
                    }));
                } else {
                    self.palette_search_task = None;
                    self.palette.awaiting_query = None;
                    let (threads, results) = super::palette::search_store_threads_in_memory(
                        &self.store,
                        &query,
                        super::palette::PALETTE_SEARCH_PAGE_SIZE,
                    );
                    self.palette.threads = threads;
                    self.palette.results_by_thread = results;
                }
                cx.notify();
            }
        }
    }

    pub fn activate_palette_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.palette.open {
            return;
        }
        if super::palette::is_palette_command_mode(&self.palette.query) {
            let cmds = super::palette::filter_palette_commands(&self.palette.query);
            if let Some(spec) = cmds.get(self.palette.selected_index) {
                self.execute_palette_command(spec.kind, window, cx);
            }
        } else if let Some(thread) = self.palette.threads.get(self.palette.selected_index).cloned() {
            let hit = self
                .palette
                .results_by_thread
                .get(&thread.id)
                .and_then(|r| r.body_hit.clone());
            self.activate_palette_thread_result(thread.id, hit, window, cx);
        }
    }

    pub fn activate_palette_thread_result(
        &mut self,
        thread_id: String,
        hit: Option<TranscriptSearchHit>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let query = self.palette.query.clone();
        self.close_command_palette(false, window, cx);
        if let Some(hit) = hit {
            self.select_thread_at_search_hit_with_query(thread_id, hit, query, window, cx);
        } else {
            self.select_thread(thread_id, None, window, cx);
        }
        self.composer_textarea
            .update(cx, |textarea, cx| textarea.focus(window, cx));
    }

    pub fn execute_palette_command(
        &mut self,
        kind: super::palette::PaletteCommandKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use super::palette::PaletteCommandKind;
        use crate::settings::SettingsSection;
        use crate::theme::ToastTone;
        use workbench_core::theme::ThemeMode;

        let restores_previous_focus = matches!(
            kind,
            PaletteCommandKind::ToggleTheme
                | PaletteCommandKind::ToggleReduceMotion
                | PaletteCommandKind::ToggleRightPanel
                | PaletteCommandKind::ToggleSessionNavMode
        );
        self.close_command_palette(restores_previous_focus, window, cx);

        match kind {
            PaletteCommandKind::NewThreadDefault => {
                self.start_new_thread(None, window, cx);
            }
            PaletteCommandKind::NewThreadCodex => {
                self.start_new_thread_with_harness(None, HarnessKind::Codex, window, cx);
            }
            PaletteCommandKind::NewThreadPi => {
                self.start_new_thread_with_harness(None, HarnessKind::Pi, window, cx);
            }
            PaletteCommandKind::NewThreadAgy => {
                self.start_new_thread_with_harness(None, HarnessKind::Agy, window, cx);
            }
            PaletteCommandKind::FilterSidebar => {
                self.toggle_sidebar_filter(window, cx);
            }
            PaletteCommandKind::FocusComposer => {
                self.composer_textarea
                    .update(cx, |ta, cx| ta.focus(window, cx));
                cx.notify();
            }
            PaletteCommandKind::SelectModel => {
                self.toggle_composer_menu(crate::composer::ComposerPopupMenu::Model, cx);
            }
            PaletteCommandKind::SelectThinking => {
                self.toggle_composer_menu(crate::composer::ComposerPopupMenu::Thinking, cx);
            }
            PaletteCommandKind::SelectAgyMode => {
                if self.store.active_remote_thread.is_none()
                    && self.store.active_harness() == HarnessKind::Agy
                {
                    self.toggle_composer_menu(crate::composer::ComposerPopupMenu::AgyMode, cx);
                } else {
                    self.show_toast(
                        ToastTone::Info,
                        "当前会话非本地 agy 引擎，无法切换 agy 模式",
                        cx,
                    );
                }
            }
            PaletteCommandKind::OpenPending => {
                self.open_pending_list(window, cx);
            }
            PaletteCommandKind::OpenChanges => {
                self.open_right_panel_changes(&[], cx);
            }
            PaletteCommandKind::OpenLibrary => {
                self.open_inspector(InspectorPage::Library, true, Some(window), cx);
            }
            PaletteCommandKind::OpenSessionPrompts => {
                self.open_command_palette(window, cx);
                self.palette.scope = super::palette::Scope::Messages;
                self.palette.selected_index = 0;
                cx.notify();
            }
            PaletteCommandKind::OpenSettings => {
                self.open_settings(Some(SettingsSection::Appearance), cx);
            }
            PaletteCommandKind::OpenWorkspaces => {
                self.open_settings(Some(SettingsSection::Workspaces), cx);
            }
            PaletteCommandKind::OpenPeers => {
                self.open_settings(Some(SettingsSection::Peers), cx);
            }
            PaletteCommandKind::OpenMonitor => {
                self.open_settings(Some(SettingsSection::Monitor), cx);
            }
            PaletteCommandKind::OpenLocalDir => {
                self.prompt_open_local_workspace(window, cx);
            }
            PaletteCommandKind::ImportLocalSessions => {
                self.open_import_sessions_modal(None, window, cx);
            }
            PaletteCommandKind::ToggleTheme => {
                self.toggle_theme(window, cx);
                let msg = if self.theme_mode == ThemeMode::Dark {
                    "已切换至深色主题"
                } else {
                    "已切换至浅色主题"
                };
                self.show_toast(ToastTone::Info, msg, cx);
            }
            PaletteCommandKind::ToggleReduceMotion => {
                let reduced = crate::theme::toggle_reduce_motion_preference(cx);
                let msg = if reduced {
                    "已开启减弱动态"
                } else {
                    "已恢复完整动态"
                };
                self.show_toast(ToastTone::Info, msg, cx);
                window.refresh();
                cx.notify();
            }
            PaletteCommandKind::ToggleRightPanel => {
                self.toggle_right_panel(window, cx);
            }
            PaletteCommandKind::ToggleSessionNavMode => {
                self.toggle_session_nav_mode(cx);
            }
        }
    }
}

/// Resolves `raw_path` to an existing local directory (falling back to parent if `raw_path` is a file).
pub(crate) fn resolve_existing_dir(raw_path: &str) -> Result<std::path::PathBuf, String> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err("当前会话没有可用的本地工作区路径".to_string());
    }
    let candidate = std::path::Path::new(trimmed);
    if !candidate.exists() {
        return Err(format!("本地目录不存在：{trimmed}"));
    }
    if candidate.is_dir() {
        return Ok(candidate.to_path_buf());
    }
    if let Some(parent) = candidate.parent()
        && parent.is_dir()
    {
        return Ok(parent.to_path_buf());
    }
    Err(format!("路径不是有效目录：{trimmed}"))
}

/// Builds platform-ordered system terminal launch candidates (`WO-048 AC-3`).
pub(crate) fn terminal_command_candidates(
    dir: &std::path::Path,
) -> Vec<(&'static str, Vec<std::ffi::OsString>)> {
    #[cfg(windows)]
    {
        vec![
            ("wt.exe", vec!["-d".into(), dir.as_os_str().to_os_string()]),
            ("powershell.exe", vec!["-NoExit".into()]),
            ("cmd.exe", vec!["/K".into()]),
        ]
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        vec![
            ("x-terminal-emulator", Vec::new()),
            (
                "gnome-terminal",
                vec!["--working-directory".into(), dir.as_os_str().to_os_string()],
            ),
            (
                "konsole",
                vec!["--workdir".into(), dir.as_os_str().to_os_string()],
            ),
            (
                "xfce4-terminal",
                vec!["--working-directory".into(), dir.as_os_str().to_os_string()],
            ),
        ]
    }
    #[cfg(target_os = "macos")]
    {
        let app = if std::path::Path::new("/Applications/iTerm.app").is_dir() {
            "iTerm"
        } else if std::path::Path::new("/Applications/Ghostty.app").is_dir() {
            "Ghostty"
        } else {
            "Terminal"
        };
        let target = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
        vec![(
            "open",
            vec!["-a".into(), app.into(), target.into_os_string()],
        )]
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = dir;
        Vec::new()
    }
}

/// Builds platform-ordered OS file manager launch candidates (`WO-048 AC-3`).
pub(crate) fn folder_command_candidates(
    dir: &std::path::Path,
) -> Vec<(&'static str, Vec<std::ffi::OsString>)> {
    #[cfg(windows)]
    {
        vec![("explorer.exe", vec![dir.as_os_str().to_os_string()])]
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let target = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
        vec![("xdg-open", vec![target.into_os_string()])]
    }
    #[cfg(target_os = "macos")]
    {
        let target = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
        vec![("open", vec![target.into_os_string()])]
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = dir;
        Vec::new()
    }
}

fn spawn_first_available_command(
    dir: &std::path::Path,
    candidates: Vec<(&'static str, Vec<std::ffi::OsString>)>,
    needs_console_fallback: bool,
) -> Result<&'static str, String> {
    let mut last_error: Option<(&'static str, std::io::Error)> = None;
    for (program, args) in candidates {
        let mut cmd = std::process::Command::new(program);
        cmd.args(&args).current_dir(dir);
        #[cfg(windows)]
        if needs_console_fallback && program != "wt.exe" {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
            cmd.creation_flags(CREATE_NEW_CONSOLE);
        }
        #[cfg(not(windows))]
        let _ = needs_console_fallback;
        match cmd.spawn() {
            Ok(child) => {
                #[cfg(unix)]
                {
                    let mut child = child;
                    std::thread::spawn(move || {
                        let _ = child.wait();
                    });
                }
                #[cfg(not(unix))]
                {
                    drop(child);
                }
                return Ok(program);
            }
            Err(err) => {
                last_error = Some((program, err));
            }
        }
    }
    match last_error {
        Some((program, err)) => Err(format!("无法启动 {program}：{err}")),
        None => Err("当前平台暂不支持该快捷操作".to_string()),
    }
}

pub(crate) fn launch_system_terminal(raw_path: &str) -> Result<&'static str, String> {
    let dir = resolve_existing_dir(raw_path)?;
    spawn_first_available_command(&dir, terminal_command_candidates(&dir), true)
}

pub(crate) fn launch_system_folder(raw_path: &str) -> Result<&'static str, String> {
    let dir = resolve_existing_dir(raw_path)?;
    spawn_first_available_command(&dir, folder_command_candidates(&dir), false)
}

/// Pending async jump triggered from the Library panel (`WO-030`).
/// Scoped by `(host_id, thread_id)` so unrelated thread/remote switches never replay a stale jump.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingLibraryAssetJump {
    pub host_id: Option<String>,
    pub thread_id: String,
    #[allow(dead_code)]
    pub item_id: Option<String>,
}

pub(crate) fn parse_remote_thread_error_scope(operation: &str) -> Option<(&str, &str)> {
    let inner = operation
        .strip_prefix("OpenRemoteThread(")
        .or_else(|| operation.strip_prefix("RemoteThreadStream("))?
        .strip_suffix(')')?;
    inner.split_once('/')
}

impl PendingLibraryAssetJump {
    pub fn matches_local(&self, thread_id: &str) -> bool {
        self.host_id.is_none() && self.thread_id == thread_id
    }

    pub fn matches_remote(&self, host_id: &str, thread_id: &str) -> bool {
        self.host_id.as_deref() == Some(host_id) && self.thread_id == thread_id
    }

    pub fn should_clear_on_rejected_operation(&self, operation: &str) -> bool {
        if operation == "LoadTranscriptUntilSeq" {
            return self.host_id.is_none();
        }
        if operation == "OpenRemoteThread" {
            return self.host_id.is_some();
        }
        if let Some((host_id, thread_id)) = parse_remote_thread_error_scope(operation) {
            return self.matches_remote(host_id, thread_id);
        }
        false
    }
}

/// Pure navigation plan resolved when clicking a Library asset's "jump to source" button (`WO-030`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LibraryAssetJumpPlan {
    /// Target item is already resident in the currently active (local or remote) thread.
    RevealInActiveThread {
        thread_id: String,
        item_id: String,
        item_seq: Option<i64>,
        #[allow(dead_code)]
        row_index: usize,
    },
    /// Asset has honest thread-level provenance (no specific item anchor) and the user is
    /// already viewing that thread.
    FocusActiveThread {
        #[allow(dead_code)]
        thread_id: String,
    },
    /// Target item belongs to the active local thread, but lies before `earliest_loaded_seq`.
    LoadEarlierInActiveLocalThread {
        thread_id: String,
        item_id: String,
        target_seq: i64,
        before_seq: i64,
    },
    /// Target item belongs to the active local thread's in-memory `archived_history_pages`.
    LoadInMemoryHistoryInActiveThread {
        thread_id: String,
        item_id: String,
        item_seq: Option<i64>,
    },
    /// Target item (or thread-only provenance) belongs to a different local thread -> switch.
    SwitchLocalThread {
        thread_id: String,
        item_id: Option<String>,
        item_seq: Option<i64>,
    },
    /// Target item (or thread-only provenance) belongs to a different remote thread -> open.
    OpenRemoteThread {
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
        item_id: Option<String>,
        item_seq: Option<i64>,
    },
    /// Target thread or item cannot be located.
    Unavailable(&'static str),
}

pub(crate) fn resolve_library_asset_jump_plan(
    store: &WorkbenchStore,
    has_core_handle: bool,
    source: &AssetSourceLocation,
) -> LibraryAssetJumpPlan {
    if !source.is_valid() {
        return LibraryAssetJumpPlan::Unavailable("该文件暂无可跳转的回复定位");
    }

    let thread_id = source.source_thread_id.clone();
    let item_id = source
        .target_item_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let item_seq = source.target_item_seq;

    if let Some(ref host_id) = source.source_host_id {
        if let Some(remote) = store
            .active_remote_thread
            .as_ref()
            .filter(|r| &r.host_id == host_id && r.summary.thread_id == thread_id)
        {
            let Some(item_id) = item_id else {
                return LibraryAssetJumpPlan::FocusActiveThread { thread_id };
            };
            if let Some(row_index) = remote.thread.find_transcript_item_index(&item_id) {
                return LibraryAssetJumpPlan::RevealInActiveThread {
                    thread_id,
                    item_id,
                    item_seq,
                    row_index,
                };
            }
            return LibraryAssetJumpPlan::Unavailable("当前远端会话视图中未找到对应回复");
        }
        return LibraryAssetJumpPlan::OpenRemoteThread {
            host_id: host_id.clone(),
            thread_id,
            shared_workspace_id: source.source_shared_workspace_id.clone(),
            item_id,
            item_seq,
        };
    }

    if store.active_remote_thread.is_none()
        && let Some(active) = store
            .active_display_thread()
            .filter(|t| t.id == thread_id)
    {
        let Some(item_id) = item_id else {
            return LibraryAssetJumpPlan::FocusActiveThread { thread_id };
        };
        let row_index = active
            .find_transcript_item_index(&item_id)
            .or_else(|| {
                let target_seq = item_seq?;
                store
                    .active_thread_item_seqs
                    .iter()
                    .find_map(|(id, seq)| (*seq == target_seq).then_some(id.as_str()))
                    .and_then(|id| active.find_transcript_item_index(id))
            });
        if let Some(row_index) = row_index {
            return LibraryAssetJumpPlan::RevealInActiveThread {
                thread_id,
                item_id,
                item_seq,
                row_index,
            };
        }
        if has_core_handle {
            if let (Some(target_seq), Some(before_seq)) = (
                item_seq.filter(|&s| s > 0),
                active.earliest_loaded_seq,
            ) && target_seq < before_seq
            {
                return LibraryAssetJumpPlan::LoadEarlierInActiveLocalThread {
                    thread_id,
                    item_id,
                    target_seq,
                    before_seq,
                };
            }
            return LibraryAssetJumpPlan::Unavailable("当前会话中未找到该文件对应的回复位置");
        }
        if active.has_more_history() {
            return LibraryAssetJumpPlan::LoadInMemoryHistoryInActiveThread {
                thread_id,
                item_id,
                item_seq,
            };
        }
        return LibraryAssetJumpPlan::Unavailable("当前会话中未找到该文件对应的回复位置");
    }

    if has_core_handle || store.threads.iter().any(|t| t.id == thread_id) {
        LibraryAssetJumpPlan::SwitchLocalThread {
            thread_id,
            item_id,
            item_seq,
        }
    } else {
        LibraryAssetJumpPlan::Unavailable("对应会话已不存在")
    }
}

/// Merges historical active threads loaded on demand for one expanded workspace into `store`
/// without clobbering resident in-memory thread snapshots or active transcripts (`WO-112`).
pub(super) fn merge_loaded_workspace_threads(
    store: &mut WorkbenchStore,
    threads: Vec<ThreadSummary>,
) {
    if threads.is_empty() {
        return;
    }
    let unfiltered = store.filter.search_query.trim().is_empty() && !store.filter.inbox_only;
    let mut existing_ids: BTreeSet<String> = store.threads.iter().map(|t| t.id.clone()).collect();
    let mut added_ids: Vec<String> = Vec::new();
    for summary in threads {
        if store.is_thread_archived(&summary.id) {
            continue;
        }
        let tid = summary.id.clone();
        if existing_ids.insert(tid.clone()) {
            store.threads.push(summary);
            added_ids.push(tid);
        }
    }
    if added_ids.is_empty() {
        return;
    }
    store.threads.sort_by(|a, b| {
        b.updated_at_ms
            .cmp(&a.updated_at_ms)
            .then_with(|| a.id.cmp(&b.id))
    });
    if unfiltered && let Some(ref mut result_ids) = store.sqlite_search_result_ids {
        let mut present: BTreeSet<String> = result_ids.iter().cloned().collect();
        for tid in added_ids {
            if present.insert(tid.clone()) {
                result_ids.push(tid);
            }
        }
        let order: BTreeMap<&str, usize> = store
            .threads
            .iter()
            .enumerate()
            .map(|(ix, t)| (t.id.as_str(), ix))
            .collect();
        result_ids.sort_by_key(|id| order.get(id.as_str()).copied().unwrap_or(usize::MAX));
    }
}
