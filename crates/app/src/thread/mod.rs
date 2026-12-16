//! Center conversation paper sheet (`r-xl = 22 DIP`, exact `48 DIP` header,
//! centered empty state with workspace selector & composer card, virtualized `gpui::list`
//! transcript with reading anchor / jump-to-bottom / history pagination, segment & code-block
//! selection, whole-message copy, and bottom floating dock).

pub mod annotations;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, Context, Entity, FocusHandle, FollowMode, Image, InteractiveElement, IntoElement,
    ListAlignment, ListOffset, ListState, MouseButton, ObjectFit, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, StyledImage as _, Task, WeakEntity, Window, div, img, list,
    prelude::FluentBuilder as _, px, svg,
};
use gpui_base::{GlobalState, TextSelectionScopeId};
use gpui_component::input::{InputState, TextareaState};
use gpui_component::text::{TextView, TextViewState};
use gpui_kit_assets::IconName;
use workbench_core::layout::{
    LayoutMetrics, THREAD_HEADER_HEIGHT, WindowChromeMode, WindowControlsSlot,
};
use workbench_core::lifecycle::DisconnectBannerState;
use workbench_core::model::{
    ActiveRemoteThreadState, AgyBackgroundStatus, AgyPlanSnapshot, AgyPlanStepStatus,
    DraftAnnotation, FORK_DISK_DISCLAIMER, ForkMode, HarnessKind, ScrollAnchorState, ScrollCommand,
    StreamApplyResult, StreamDeltaBatcher, ThreadForkInfo, ThreadReference, ThreadRunState,
    ThreadSummary, ThreadWorktreeInfo, TranscriptItem, WorkbenchStore, format_fork_origin_summary,
    parse_workbench_anchor_url, resolve_assistant_annotation_context,
};
use workbench_core::peer::PairedPeerRecord;
use workbench_core::theme::SignalPriority;

use crate::cards::{render_interaction_card, render_tool_call_card};
use crate::composer::{
    ComposerCardProps, ComposerPlacement, ComposerPopupMenu, format_composer_status_strip,
    format_reference_chip_title, format_reference_host_tag, render_composer_card,
};
use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;
use crate::thread::annotations::{TranscriptTextViewCache, render_anchor_jump_pills};
use crate::window::{drag_spacer, render_window_controls};

const LIST_OVERDRAW_PX: f32 = 360.0;
const COPIED_FEEDBACK_DURATION: Duration = Duration::from_millis(1800);

/// Stateful GPUI controller bridging `workbench_core`'s pure transcript state machines
/// (`ScrollAnchorState`, `StreamDeltaBatcher`) with `gpui::ListState` and `gpui-component`
/// `TextViewState` / window-level `TextSelection` (`V3-11`).
pub struct TranscriptController {
    pub active_thread_id: Option<String>,
    pub list_state: ListState,
    pub scroll_anchor: ScrollAnchorState,
    pub selection_scope: TextSelectionScopeId,
    pub text_views: TranscriptTextViewCache,
    pub focused_annotation_id: Option<String>,
    pub focus_handle: FocusHandle,
    pub stream_batcher: StreamDeltaBatcher,
    pub stream_started_at: Instant,
    stream_flush_task: Option<Task<()>>,
    copied_feedback_key: Option<String>,
    copied_clear_task: Option<Task<()>>,
}

impl TranscriptController {
    pub fn new(
        initial_thread_id: Option<String>,
        initial_count: usize,
        weak_shell: WeakEntity<WorkbenchShell>,
        cx: &mut Context<WorkbenchShell>,
    ) -> Self {
        let list_state = ListState::new(initial_count, ListAlignment::Top, px(LIST_OVERDRAW_PX));
        list_state.set_follow_mode(FollowMode::Tail);
        if initial_count > 0 {
            list_state.scroll_to_end();
        }
        list_state.set_scroll_handler(move |_, _, cx| {
            let weak = weak_shell.clone();
            // Defer until GPUI releases `ListState`'s internal `RefCell` borrow.
            cx.defer(move |cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.on_transcript_scrolled(cx);
                });
            });
        });

        Self {
            active_thread_id: initial_thread_id,
            list_state,
            scroll_anchor: ScrollAnchorState::AtBottom,
            selection_scope: TextSelectionScopeId::default(),
            text_views: TranscriptTextViewCache::default(),
            focused_annotation_id: None,
            focus_handle: cx.focus_handle(),
            stream_batcher: StreamDeltaBatcher::default(),
            stream_started_at: Instant::now(),
            stream_flush_task: None,
            copied_feedback_key: None,
            copied_clear_task: None,
        }
    }

    pub fn now_ms(&self) -> u64 {
        self.stream_started_at.elapsed().as_millis() as u64
    }

    pub fn set_stream_flush_task(&mut self, task: Option<Task<()>>) {
        self.stream_flush_task = task;
    }

    pub fn has_stream_flush_task(&self) -> bool {
        self.stream_flush_task.is_some()
    }

    /// Resets virtual list bookkeeping and synchronously evicts all cached `Entity<TextViewState>`
    /// instances & highlight caches when switching active thread (or entering empty state).
    pub fn reset_for_thread(
        &mut self,
        thread: Option<&ThreadSummary>,
        focused_interaction_id: Option<&str>,
    ) {
        let next_tid = thread.map(|t| t.id.clone());
        self.active_thread_id = next_tid.clone();
        self.text_views.evict_for_thread_switch(next_tid);
        self.focused_annotation_id = None;
        self.scroll_anchor = ScrollAnchorState::AtBottom;

        let count = thread.map_or(0, |t| t.transcript.len());
        self.list_state.reset(count);

        if let (Some(thread), Some(target_id)) = (thread, focused_interaction_id)
            && let Some(ScrollCommand::RevealItem { index }) =
                self.scroll_anchor.focus_interaction(&thread.transcript, target_id)
        {
            self.list_state.set_follow_mode(FollowMode::Normal);
            self.list_state.scroll_to(ListOffset {
                item_ix: index,
                offset_in_item: px(0.),
            });
            return;
        }

        self.list_state.set_follow_mode(FollowMode::Tail);
        if count > 0 {
            self.list_state.scroll_to_end();
        }
    }

    /// Scrolls the virtualized transcript list to `index` and pauses tail-following so an
    /// annotation anchor jump (`reveal_range`) can bring the exact source line into view.
    pub fn scroll_to_item(&mut self, index: usize) {
        self.list_state.pause_following_tail();
        self.list_state.scroll_to(ListOffset {
            item_ix: index,
            offset_in_item: px(0.),
        });
    }

    /// Scrolls the already-active thread's virtual list to reveal `interaction_id`.
    pub fn focus_interaction_in_active_thread(
        &mut self,
        thread: &ThreadSummary,
        interaction_id: &str,
    ) {
        if let Some(ScrollCommand::RevealItem { index }) = self
            .scroll_anchor
            .focus_interaction(&thread.transcript, interaction_id)
        {
            self.list_state.pause_following_tail();
            self.list_state.scroll_to(ListOffset {
                item_ix: index,
                offset_in_item: px(0.),
            });
        }
    }

    /// Reconciles `ScrollAnchorState` from `ListState` after a user scroll event settles.
    pub fn sync_scroll_anchor(&mut self, thread: Option<&ThreadSummary>) {
        let max_scroll_y = self.list_state.max_offset_for_scrollbar().y;
        let at_bottom = max_scroll_y <= px(0.)
            || self.list_state.is_following_tail()
            || self.list_state.is_scrolled_to_end().unwrap_or(false)
            || (-self.list_state.scroll_px_offset_for_scrollbar().y) >= max_scroll_y - px(1.0);
        let top = self.list_state.logical_scroll_top();
        let top_item_id = thread
            .and_then(|t| t.transcript.get(top.item_ix))
            .map(TranscriptItem::id);

        self.scroll_anchor
            .on_user_scroll(at_bottom, top_item_id, f32::from(top.offset_in_item));
    }

    /// Remeasures a single virtual list row after height-changing state updates
    /// (e.g. expanding/collapsing a tool card or resolving an inline interaction card).
    pub fn remeasure_item(&mut self, index: usize) {
        self.list_state.remeasure_items(index..index + 1);
    }

    /// Applies a batched tail streaming update without disturbing earlier rows or active selection.
    pub fn apply_tail_stream_update(&mut self, result: StreamApplyResult) {
        match result {
            StreamApplyResult::UpdatedExisting { index } => {
                self.list_state.remeasure_items(index..index + 1);
            }
            StreamApplyResult::AppendedNew { index } => {
                self.list_state.splice(index..index, 1);
            }
        }
        if self.scroll_anchor.on_tail_appended() == ScrollCommand::ScrollToBottom {
            self.list_state.set_follow_mode(FollowMode::Tail);
            self.list_state.scroll_to_end();
        }
    }

    /// Appends a user-submitted turn at the tail and snaps back to bottom.
    pub fn on_user_message_appended(&mut self, new_index: usize) {
        self.list_state.splice(new_index..new_index, 1);
        self.jump_to_bottom();
    }

    /// Updates virtualized rows after stopping an active turn (remeasures interrupted tools
    /// and splices the stop audit notice at `notice_index`).
    pub fn on_turn_stopped(&mut self, notice_index: usize, interrupted_tools: &[usize]) {
        for &idx in interrupted_tools {
            self.list_state.remeasure_items(idx..idx + 1);
        }
        self.list_state.splice(notice_index..notice_index, 1);
        if self.scroll_anchor.on_tail_appended() == ScrollCommand::ScrollToBottom {
            self.list_state.set_follow_mode(FollowMode::Tail);
            self.list_state.scroll_to_end();
        }
    }

    /// Snapshots the top visible item ID & pixel offset before prepending older history pages.
    pub fn top_anchor_snapshot(&self, thread: &ThreadSummary) -> Option<(String, f32)> {
        let top = self.list_state.logical_scroll_top();
        let item = thread.transcript.get(top.item_ix)?;
        Some((item.id().to_string(), f32::from(top.offset_in_item)))
    }

    /// Splices `prepended_count` older items at the front and applies anchor compensation so
    /// the reader stays locked on the same message without jumping to top or bottom.
    pub fn apply_history_prepend(
        &mut self,
        thread: &ThreadSummary,
        prepended_count: usize,
        fallback_top: Option<(String, f32)>,
    ) {
        if prepended_count == 0 {
            return;
        }
        self.list_state.splice(0..0, prepended_count);
        let fallback_ref = fallback_top
            .as_ref()
            .map(|(id, offset)| (id.as_str(), *offset));
        if let ScrollCommand::ScrollToItemOffset { index, offset_px } = self
            .scroll_anchor
            .on_history_prepended(&thread.transcript, fallback_ref)
        {
            self.list_state.pause_following_tail();
            self.list_state.scroll_to(ListOffset {
                item_ix: index,
                offset_in_item: px(offset_px),
            });
        }
    }

    pub fn jump_to_bottom(&mut self) {
        let _ = self.scroll_anchor.jump_to_bottom();
        self.list_state.set_follow_mode(FollowMode::Tail);
        self.list_state.scroll_to_end();
    }

    pub fn show_jump_to_bottom(&self) -> bool {
        self.scroll_anchor.show_jump_to_bottom()
    }

    pub fn show_load_earlier_banner(&self, thread: &ThreadSummary) -> bool {
        if !thread.has_more_history() {
            return false;
        }
        let top = self.list_state.logical_scroll_top();
        top.item_ix <= 1 || self.list_state.max_offset_for_scrollbar().y <= px(0.)
    }

    pub fn copied_feedback_key(&self) -> Option<&str> {
        self.copied_feedback_key.as_deref()
    }

    pub fn mark_copied(&mut self, key: String, cx: &mut Context<WorkbenchShell>) {
        self.copied_feedback_key = Some(key);
        self.copied_clear_task = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor().timer(COPIED_FEEDBACK_DURATION).await;
            let _ = weak.update(cx, |this, cx| {
                this.clear_copied_feedback(cx);
            });
        }));
    }

    pub fn clear_copied_feedback(&mut self) {
        self.copied_feedback_key = None;
        self.copied_clear_task = None;
    }
}

pub struct ThreadSheetProps<'a> {
    pub metrics: &'a LayoutMetrics,
    pub chrome_mode: WindowChromeMode,
    pub store: &'a WorkbenchStore,
    pub composer: &'a Entity<TextareaState>,
    pub can_send: bool,
    pub draft_image_thumbnails: &'a BTreeMap<String, Arc<Image>>,
    pub is_submitting: bool,
    pub is_composing: bool,
    pub open_composer_menu: Option<ComposerPopupMenu>,
    pub list_state: ListState,
    pub transcript_focus: FocusHandle,
    pub show_jump_to_bottom: bool,
    pub show_load_earlier: bool,
    pub archived_pages_remaining: usize,
    pub agy_plan_expanded: bool,
    pub core_error: Option<&'a str>,
    pub shell: WeakEntity<WorkbenchShell>,
}

pub fn render_thread_sheet(
    theme: &GpuiTheme,
    props: ThreadSheetProps<'_>,
    window: &Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let metrics = props.metrics;
    let store = props.store;
    let active_remote = store.active_remote_thread();
    let active_thread = store.active_display_thread();
    let workspace_name = active_remote
        .map(|r| r.shared_workspace_id.as_str())
        .or_else(|| store.active_thread_workspace().map(|w| w.name.as_str()))
        .unwrap_or("未选择工作区");
    let active_harness = store.active_harness();
    let active_models = store.active_available_models();
    let active_thinking_levels = store.active_thinking_levels();
    let active_agy_bg = store
        .active_thread()
        .filter(|t| t.harness == HarnessKind::Agy)
        .and_then(|t| store.agy_background_status_for(&t.id));
    let active_agy_plan = if active_remote.is_none() {
        store
            .active_thread()
            .filter(|t| t.harness == HarnessKind::Agy)
            .and_then(|t| store.agy_plan_for(&t.id).map(|plan| (t.id.clone(), plan)))
    } else {
        None
    };
    let active_worktree = if active_remote.is_none() {
        store
            .active_thread()
            .and_then(|t| store.thread_worktree_for(&t.id))
    } else {
        None
    };
    let active_fork_info = if active_remote.is_none() {
        store
            .active_thread()
            .and_then(|t| store.thread_fork_for(&t.id))
    } else {
        None
    };
    let is_agy_bg_listening_only = active_remote.is_none()
        && active_thread.is_some_and(|t| {
            t.harness == HarnessKind::Agy
                && !t.has_pending_interactions()
                && t.state
                    .running_summary()
                    .is_some_and(|s| s.starts_with("后台监听中"))
        });
    // R-009: include NeedsAttention / pending interactions so users can stop & settle from the dock;
    // when agy foreground turn ended and only background listening remains, keep Send available.
    let is_running = active_remote.is_none()
        && active_thread.is_some_and(|t| {
            (t.state.is_running() && !is_agy_bg_listening_only)
                || t.state == ThreadRunState::NeedsAttention
                || t.has_pending_interactions()
        });
    let turn_metrics = store.active_turn_metrics();
    let state_label = if let Some(remote) = active_remote {
        Some(match &remote.summary.state {
            ThreadRunState::Running { .. } => "远端运行中",
            ThreadRunState::NeedsAttention => "远端待审批",
            ThreadRunState::Completed => "远端已完成",
            ThreadRunState::Idle => "远端实时订阅中",
        })
    } else if is_agy_bg_listening_only
        || active_agy_bg.is_some_and(AgyBackgroundStatus::is_listening)
    {
        Some("后台监听中")
    } else {
        active_thread.map(|t| t.state.label())
    };
    let (status_left, status_right) = format_composer_status_strip(
        &turn_metrics,
        state_label,
        workspace_name,
        metrics.right_panel_auto_collapsed,
        active_thread.is_none(),
    );
    let status_right = if let Some(remote) = active_remote {
        format!("远程 · {} / {}", remote.host_display_name, workspace_name)
    } else {
        status_right
    };
    let status_left = match props.core_error {
        Some(err) => format!("提示：{err}"),
        None => status_left,
    };
    let active_draft_key = store.active_composer_draft_key();
    let compact_toolbar = metrics.is_drawer_mode || metrics.main_width < 560.0;

    div()
        .id("workbench-thread-sheet")
        .flex_1()
        .min_w(px(0.))
        .h_full()
        .flex()
        .flex_col()
        .rounded(theme.r_shell)
        .bg(theme.panel)
        .border_1()
        .border_color(theme.line)
        .overflow_hidden()
        // Exact 48 DIP thread header
        .child(render_thread_header(
            theme,
            metrics,
            props.chrome_mode,
            workspace_name,
            active_remote,
            active_thread,
            active_worktree,
            active_harness,
            active_agy_bg,
            window,
            cx,
        ))
        // V3-07: Lightweight single-line Worktree branch + path strip (zero footprint when absent)
        .when_some(active_worktree, |sheet, wt| {
            sheet.child(render_thread_worktree_strip(theme, wt))
        })
        // V3-19: Fork origin bar with clickable jump-back to source thread & mandatory disk disclaimer
        .when_some(active_fork_info, |sheet, fork| {
            sheet.child(render_thread_fork_strip(theme, fork, cx))
        })
        // V3-12: Lightweight collapsible single-line agy plan bar (zero footprint when absent/non-agy)
        .when_some(active_agy_plan, |sheet, (tid, plan)| {
            sheet.child(render_agy_plan_strip(
                theme,
                tid,
                plan,
                props.agy_plan_expanded,
                cx,
            ))
        })
        // Either centered empty state (M0-05) or virtualized active thread transcript (M0-06/07)
        .when(active_thread.is_none(), |sheet| {
            sheet.child(render_empty_state(
                theme,
                store,
                props.composer,
                props.can_send,
                props.draft_image_thumbnails,
                props.is_submitting,
                props.is_composing,
                props.open_composer_menu,
                &turn_metrics,
                workspace_name,
                active_harness,
                &active_models,
                &active_thinking_levels,
                compact_toolbar,
                status_left.clone(),
                status_right.clone(),
                window,
                cx,
            ))
        })
        .when_some(active_thread, |sheet, thread| {
            let disconnect_banner = if active_remote.is_none() {
                store.disconnect_banner_for(&thread.id).cloned()
            } else {
                None
            };
            let resync_notice = active_remote.and_then(|r| r.resync_notice.clone());
            let active_tid = thread.id.clone();
            sheet
                .when_some(resync_notice, |s, notice| {
                    s.child(
                        div()
                            .px(px(14.))
                            .py(px(5.))
                            .bg(theme.accent_soft)
                            .border_b_1()
                            .border_color(theme.brand.opacity(0.32))
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.accent_ink)
                            .child(notice),
                    )
                })
                .child(render_thread_transcript_body(
                    theme,
                    thread,
                    active_fork_info,
                    props.list_state.clone(),
                    props.transcript_focus.clone(),
                    props.show_jump_to_bottom,
                    props.show_load_earlier,
                    props.archived_pages_remaining,
                    props.shell.clone(),
                    cx,
                ))
                .child(
                    div()
                        .px(px(if metrics.is_drawer_mode || metrics.main_width < 480.0 {
                            10.
                        } else {
                            18.
                        }))
                        .pb(px(14.))
                        .pt(px(6.))
                        .flex_shrink_0()
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .w_full()
                                .max_w(px(760.))
                                .flex()
                                .flex_col()
                                .gap(px(8.))
                                .when_some(disconnect_banner, |dock, banner| {
                                    dock.child(render_disconnect_recovery_banner(
                                        theme,
                                        &active_tid,
                                        &banner,
                                        cx,
                                    ))
                                })
                                .child(render_composer_card(
                                    theme,
                                    ComposerCardProps {
                                        placement: ComposerPlacement::BottomDock,
                                        textarea: props.composer,
                                        can_send: props.can_send,
                                        is_running,
                                        is_submitting: props.is_submitting,
                                        is_composing: props.is_composing,
                                        workspace_name,
                                        active_harness,
                                        selected_model: store.selected_model(),
                                        available_models: &active_models,
                                        thinking_level: store.thinking_level,
                                        available_thinking_levels: &active_thinking_levels,
                                        open_menu: props.open_composer_menu,
                                        references: store
                                            .draft_references_for(active_draft_key.as_deref()),
                                        annotations: store
                                            .draft_annotations_for(active_draft_key.as_deref()),
                                        images: store
                                            .draft_images_for(active_draft_key.as_deref()),
                                        image_thumbnails: props.draft_image_thumbnails,
                                        paired_peers: &store.paired_peers,
                                        turn_metrics: &turn_metrics,
                                        compact_toolbar,
                                        status_left: status_left.clone(),
                                        status_right: status_right.clone(),
                                    },
                                    window,
                                    cx,
                                )),
                        ),
                )
        })
}

fn render_agy_plan_strip(
    theme: &GpuiTheme,
    thread_id: String,
    plan: &AgyPlanSnapshot,
    expanded: bool,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let completed = plan.completed_count();
    let total = plan.total_count();
    let summary = plan.header_summary();
    let progress_ratio = if total > 0 {
        (completed as f32 / total as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let bar_fill_px = (48.0 * progress_ratio).round();
    let chevron_icon = if expanded {
        IconName::ChevronDown
    } else {
        IconName::ChevronRight
    };
    let all_done = total > 0 && completed == total;

    div()
        .id("thread-agy-plan-strip")
        .flex_shrink_0()
        .flex()
        .flex_col()
        .border_b_1()
        .border_color(theme.line)
        .bg(theme.inset.opacity(0.65))
        .child(
            div()
                .id("btn-toggle-agy-plan")
                .h(px(30.))
                .px(px(14.))
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_agy_plan_expanded(thread_id.clone(), cx);
                }))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .flex_1()
                        .min_w(px(0.))
                        .child(
                            svg()
                                .path(chevron_icon.path())
                                .size(px(12.))
                                .flex_shrink_0()
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(if all_done { theme.good_ink } else { theme.text })
                                .truncate()
                                .child(summary),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .flex_shrink_0()
                        .child(
                            div()
                                .w(px(48.))
                                .h(px(4.))
                                .rounded_full()
                                .bg(theme.line)
                                .overflow_hidden()
                                .child(
                                    div()
                                        .w(px(bar_fill_px))
                                        .h_full()
                                        .rounded_full()
                                        .bg(if all_done {
                                            theme.signal_success
                                        } else {
                                            theme.signal_running
                                        }),
                                ),
                        )
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .font_features(theme.tabular_nums())
                                .text_size(px(10.5))
                                .text_color(theme.text_faint)
                                .child(format!("{completed}/{total}")),
                        ),
                ),
        )
        .when(expanded, |strip| {
            strip.child(
                div()
                    .id("thread-agy-plan-steps")
                    .max_h(px(196.))
                    .overflow_y_scroll()
                    .px(px(16.))
                    .py(px(6.))
                    .bg(theme.panel)
                    .border_t_1()
                    .border_color(theme.line)
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .children(plan.entries.iter().enumerate().map(|(idx, entry)| {
                        let (icon, priority, text_color) = match entry.status {
                            AgyPlanStepStatus::Completed => (
                                IconName::CircleCheck,
                                SignalPriority::Success,
                                theme.text_muted,
                            ),
                            AgyPlanStepStatus::InProgress => (
                                IconName::CircleDot,
                                SignalPriority::Running,
                                theme.text,
                            ),
                            AgyPlanStepStatus::Pending => (
                                IconName::Circle,
                                SignalPriority::Idle,
                                theme.text_muted,
                            ),
                            AgyPlanStepStatus::Skipped => (
                                IconName::CircleX,
                                SignalPriority::Idle,
                                theme.text_faint,
                            ),
                            AgyPlanStepStatus::Failed => (
                                IconName::CircleAlert,
                                SignalPriority::Error,
                                theme.signal_error_ink,
                            ),
                        };
                        let sig = theme.signal(priority);
                        let icon_color = if priority == SignalPriority::Idle {
                            theme.text_faint
                        } else {
                            sig.dot
                        };
                        let badge_bg = sig.bg;
                        let badge_fg = if priority == SignalPriority::Idle {
                            theme.text_faint
                        } else {
                            sig.ink
                        };
                        let priority = entry
                            .priority
                            .as_deref()
                            .filter(|p| !p.trim().is_empty())
                            .map(str::to_string);
                        div()
                            .id(SharedString::from(format!("agy-plan-step-{idx}")))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .py(px(2.))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.))
                                    .flex_1()
                                    .min_w(px(0.))
                                    .child(
                                        svg()
                                            .path(icon.path())
                                            .size(px(12.))
                                            .flex_shrink_0()
                                            .text_color(icon_color),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(theme.typo.caption_size))
                                            .font_weight(if entry.status == AgyPlanStepStatus::InProgress {
                                                gpui::FontWeight::MEDIUM
                                            } else {
                                                gpui::FontWeight::NORMAL
                                            })
                                            .text_color(text_color)
                                            .truncate()
                                            .child(entry.content.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.))
                                    .flex_shrink_0()
                                    .when_some(priority, |row, prio| {
                                        row.child(
                                            div()
                                                .px(px(4.))
                                                .h(px(15.))
                                                .rounded(theme.r_chip)
                                                .bg(theme.inset)
                                                .flex()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .font(theme.fonts.mono_font.clone())
                                                        .text_size(px(9.5))
                                                        .text_color(theme.text_faint)
                                                        .child(prio),
                                                ),
                                        )
                                    })
                                    .child(
                                        div()
                                            .px(px(5.))
                                            .h(px(15.))
                                            .rounded(theme.r_chip)
                                            .bg(badge_bg)
                                            .flex()
                                            .items_center()
                                            .child(
                                                div()
                                                    .font(theme.fonts.mono_font.clone())
                                                    .text_size(px(9.5))
                                                    .text_color(badge_fg)
                                                    .child(entry.status.code()),
                                            ),
                                    ),
                            )
                    })),
            )
        })
}

fn render_disconnect_recovery_banner(
    theme: &GpuiTheme,
    thread_id: &str,
    banner: &DisconnectBannerState,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let (title, reason, prompt_text, primary_label, is_retry_prompt) = match banner {
        DisconnectBannerState::PendingCheck {
            prompt_text,
            reason,
            ..
        } => (
            "Codex 连接已断开 · 未自动重发",
            reason.as_str(),
            prompt_text.as_str(),
            "核对并恢复",
            false,
        ),
        DisconnectBannerState::RetryPrompt {
            prompt_text,
            reason,
        } => (
            "原生记录未包含本次回合 · 是否重试发送？",
            reason.as_str(),
            prompt_text.as_str(),
            "重试发送",
            true,
        ),
    };

    let preview_line = prompt_text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or(prompt_text)
        .trim();
    let mut preview_chars = preview_line.chars();
    let preview: String = preview_chars.by_ref().take(68).collect();
    let preview = if preview_chars.next().is_some() {
        format!("{preview}…")
    } else {
        preview
    };

    let primary_tid = thread_id.to_string();
    let dismiss_tid = thread_id.to_string();
    let warn_sig = theme.signal(SignalPriority::Pending);

    div()
        .id("disconnect-recovery-banner")
        .w_full()
        .px(px(12.))
        .py(px(10.))
        .rounded(theme.r_shell)
        .bg(theme.raised)
        .border_1()
        .border_color(warn_sig.border)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap(px(3.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            svg()
                                .path(IconName::CircleAlert.path())
                                .size(px(14.))
                                .text_color(warn_sig.ink),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child(title),
                        ),
                )
                .when(!preview.is_empty(), |col| {
                    col.child(
                        div()
                            .text_size(px(theme.typo.ui_sm_size))
                            .text_color(theme.text_muted)
                            .truncate()
                            .child(format!("待确认提问：{preview}")),
                    )
                })
                .when(!reason.trim().is_empty(), |col| {
                    col.child(
                        div()
                            .text_size(px(theme.typo.ui_sm_size))
                            .text_color(theme.text_faint)
                            .truncate()
                            .child(reason.to_string()),
                    )
                }),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .id("btn-disconnect-recovery-primary")
                        .h(px(28.))
                        .px(px(10.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .bg(theme.ink)
                        .hover(|s| s.opacity(0.9))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if is_retry_prompt {
                                this.confirm_disconnect_retry(primary_tid.clone(), cx);
                            } else {
                                this.check_disconnect_recovery(primary_tid.clone(), cx);
                            }
                        }))
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.ink_fg)
                                .child(primary_label),
                        ),
                )
                .child(
                    div()
                        .id("btn-disconnect-recovery-dismiss")
                        .h(px(28.))
                        .px(px(10.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .hover(|s| s.bg(theme.hover))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.dismiss_disconnect_retry(dismiss_tid.clone(), cx);
                        }))
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .text_color(theme.text_muted)
                                .child("放弃"),
                        ),
                ),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_thread_worktree_strip(
    theme: &GpuiTheme,
    wt: &ThreadWorktreeInfo,
) -> impl IntoElement {
    let branch_label = match wt.base_ref.as_deref() {
        Some(base) if !base.trim().is_empty() => format!("Worktree · {} (base: {base})", wt.branch),
        _ => format!("Worktree · {}", wt.branch),
    };
    div()
        .id("thread-worktree-info-strip")
        .px(px(14.))
        .py(px(4.))
        .bg(theme.inset)
        .border_b_1()
        .border_color(theme.line)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .flex_shrink_0()
        .child(
            div()
                .px(px(6.))
                .h(px(17.))
                .rounded(theme.r_chip)
                .bg(theme.panel)
                .border_1()
                .border_color(theme.line)
                .flex()
                .items_center()
                .flex_shrink_0()
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .text_size(px(10.))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text_muted)
                        .child(branch_label),
                ),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .font(theme.fonts.mono_font.clone())
                .text_size(px(10.5))
                .text_color(theme.text_faint)
                .truncate()
                .child(wt.path.clone()),
        )
}

/// Renders the top fork origin bar (`V3-19`): mode pill (`原生分叉` / `摘录新建`), clickable
/// source thread jump-back link, and the mandatory `FORK_DISK_DISCLAIMER` notice.
fn render_thread_fork_strip(
    theme: &GpuiTheme,
    fork: &ThreadForkInfo,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let is_fallback = fork.fork_mode == ForkMode::ExcerptFallback;
    let (pill_bg, pill_border, pill_fg) = if is_fallback {
        let sig = theme.signal(SignalPriority::Pending);
        (sig.bg, sig.border, sig.ink)
    } else {
        (theme.panel, theme.line, theme.text_muted)
    };
    let origin_summary = format_fork_origin_summary(fork);
    let source_tid = fork.forked_from_thread_id.clone();
    let source_seq = fork.forked_from_item_seq;
    let fallback_reason = fork
        .fallback_reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    div()
        .id("thread-fork-origin-strip")
        .px(px(14.))
        .py(px(5.))
        .bg(theme.inset)
        .border_b_1()
        .border_color(theme.line)
        .flex()
        .flex_col()
        .gap(px(3.))
        .flex_shrink_0()
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .id("thread-fork-mode-pill")
                        .px(px(6.))
                        .h(px(18.))
                        .rounded(theme.r_chip)
                        .bg(pill_bg)
                        .border_1()
                        .border_color(pill_border)
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .flex_shrink_0()
                        .child(
                            svg()
                                .path(IconName::GitCompare.path())
                                .size(px(11.))
                                .text_color(pill_fg),
                        )
                        .child(
                            div()
                                .text_size(px(10.5))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(pill_fg)
                                .child(fork.fork_mode.label()),
                        ),
                )
                .when_some(source_tid.clone(), |row, tid| {
                    row.child(
                        div()
                            .id("btn-jump-fork-origin")
                            .px(px(7.))
                            .h(px(20.))
                            .rounded(theme.r_chip)
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover).border_color(theme.line_strong))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.jump_to_fork_origin(tid.clone(), source_seq, window, cx);
                            }))
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child(origin_summary.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(theme.text_muted)
                                    .child("· 回看原会话"),
                            ),
                    )
                })
                .when(source_tid.is_none(), |row| {
                    row.child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme.text_muted)
                            .child(format!("{origin_summary}（原会话已删除）")),
                    )
                })
                .child(
                    div()
                        .id("thread-fork-disk-disclaimer")
                        .ml_auto()
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.signal_pending_ink)
                        .child(FORK_DISK_DISCLAIMER),
                ),
        )
        .when_some(fallback_reason, |col, reason| {
            col.child(
                div()
                    .text_size(px(10.5))
                    .text_color(theme.text_faint)
                    .child(reason),
            )
        })
}

#[allow(clippy::too_many_arguments)]
fn render_thread_header(
    theme: &GpuiTheme,
    metrics: &LayoutMetrics,
    chrome_mode: WindowChromeMode,
    workspace_name: &str,
    active_remote: Option<&ActiveRemoteThreadState>,
    active_thread: Option<&ThreadSummary>,
    active_worktree: Option<&ThreadWorktreeInfo>,
    active_harness: HarnessKind,
    active_agy_bg: Option<&AgyBackgroundStatus>,
    window: &Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let right_toggle_icon = if metrics.right_panel_visible {
        IconName::PanelRightClose
    } else {
        IconName::PanelRightOpen
    };
    let thread_title = active_thread
        .map(|t| t.title.clone())
        .unwrap_or_else(|| "新会话".to_string());
    let has_pending = active_thread.is_some_and(ThreadSummary::has_pending_interactions);
    let is_running = active_thread.is_some_and(|t| t.state.is_running());
    let harness_label = active_harness.label();
    let is_compact_header = metrics.is_drawer_mode || metrics.main_width < 480.0;
    let show_right_toggle_label = !metrics.right_panel_visible && !metrics.is_drawer_mode && metrics.main_width >= 480.0;
    // Breadcrumb row
    div()
        .id("workbench-thread-header")
        .h(px(THREAD_HEADER_HEIGHT))
        .px(px(if metrics.is_drawer_mode { 10. } else { 12. }))
        .border_b_1()
        .border_color(theme.line)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(if is_compact_header { 6. } else { 8. }))
        .flex_shrink_0()
        // Reopen sidebar button when left sidebar is collapsed
        .when(!metrics.sidebar_visible, |header| {
            header.child(
                div()
                    .id("btn-reopen-sidebar")
                    .w(px(32.))
                    .h(px(32.))
                    .rounded(theme.r_control)
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .hover(|s| s.bg(theme.hover))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_sidebar(window, cx);
                    }))
                    .child(
                        svg()
                            .path(IconName::PanelLeftOpen.path())
                            .size(px(15.))
                            .text_color(theme.text_muted),
                    ),
            )
        })
        // Workspace / thread breadcrumb + Remote host badge + Harness badge (with R-003 overflow_hidden protection)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .min_w(px(0.))
                .overflow_hidden()
                .when_some(active_remote, |row, remote| {
                    row.child(
                        div()
                            .id("thread-header-remote-host-badge")
                            .px(px(7.))
                            .h(px(20.))
                            .rounded(theme.r_chip)
                            .bg(theme.inset)
                            .border_1()
                            .border_color(theme.line)
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.))
                            .flex_shrink_0()
                            .child(
                                div()
                                    .w(px(6.))
                                    .h(px(6.))
                                    .rounded_full()
                                    .bg(theme.signal_idle),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.caption_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text_muted)
                                    .child(format!("远程 · {}", remote.host_display_name)),
                            ),
                    )
                })
                .child(
                    div()
                        .when(is_compact_header, |el| el.max_w(px(110.)).truncate())
                        .when(!is_compact_header, |el| el.flex_shrink_0())
                        .text_size(px(theme.typo.ui_sm_size))
                        .text_color(theme.text_faint)
                        .child(workspace_name.to_string()),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.ui_sm_size))
                        .text_color(theme.text_ghost)
                        .flex_shrink_0()
                        .child("/"),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.ui_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .truncate()
                        .child(thread_title),
                )
                .child(
                    div()
                        .id("thread-header-harness-badge")
                        .px(px(7.))
                        .h(px(20.))
                        .rounded(theme.r_chip)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .flex_shrink_0()
                        .when(has_pending || is_running, |badge| {
                            badge.child(
                                div()
                                    .w(px(6.))
                                    .h(px(6.))
                                    .rounded_full()
                                    .bg(if has_pending {
                                        theme.signal_pending
                                    } else {
                                        theme.signal_running
                                    }),
                            )
                        })
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text_muted)
                                .child(harness_label.to_string()),
                        ),
                )
                .when_some(active_worktree, |row, wt| {
                    row.child(
                        div()
                            .id("thread-header-worktree-badge")
                            .px(px(7.))
                            .h(px(20.))
                            .max_w(px(180.))
                            .rounded(theme.r_chip)
                            .bg(theme.inset)
                            .border_1()
                            .border_color(theme.line)
                            .flex()
                            .items_center()
                            .flex_shrink_0()
                            .child(
                                div()
                                    .font(theme.fonts.mono_font.clone())
                                    .text_size(px(theme.typo.caption_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text_muted)
                                    .truncate()
                                    .child(format!("wt:{}", wt.branch)),
                            ),
                    )
                })
                .when_some(
                    active_agy_bg.filter(|bg| bg.keepalive_active || bg.is_listening()),
                    |row, bg| {
                        let pending_sig = theme.signal(SignalPriority::Pending);
                        let pill_text = if bg.detached_task_count > 0 && bg.running_subagent_count > 0 {
                            format!(
                                "后台监听中 · {} 任务 / {} 子代理",
                                bg.detached_task_count, bg.running_subagent_count
                            )
                        } else if bg.detached_task_count > 0 {
                            format!("后台监听中 · {} 任务", bg.detached_task_count)
                        } else if bg.running_subagent_count > 0 {
                            format!("后台监听中 · {} 子代理", bg.running_subagent_count)
                        } else if bg.wake_observing {
                            "后台监听中 · 等待唤醒".to_string()
                        } else if bg.native_status == "running" {
                            "后台保活 · 原生运行中".to_string()
                        } else {
                            "状态未知 · 强制保活".to_string()
                        };
                        row.child(
                            div()
                                .id("thread-header-agy-keepalive-pill")
                                .px(px(7.))
                                .h(px(20.))
                                .rounded(theme.r_chip)
                                .bg(pending_sig.bg)
                                .border_1()
                                .border_color(pending_sig.border)
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.))
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .w(px(6.))
                                        .h(px(6.))
                                        .rounded_full()
                                        .bg(pending_sig.dot),
                                )
                                .child(
                                    div()
                                        .font_features(theme.tabular_nums())
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(pending_sig.ink)
                                        .child(pill_text),
                                ),
                        )
                    },
                ),
        )
        .child(drag_spacer(chrome_mode))
        // V3-19: Fork button in thread header (local threads fork directly; remote threads report explicit boundary)
        .when_some(active_thread, |header, thread| {
            let fork_tid = thread.id.clone();
            let remote_host = active_remote.map(|r| r.host_id.clone());
            header.child(
                div()
                    .id("btn-fork-active-thread")
                    .h(px(28.))
                    .px(px(9.))
                    .rounded(theme.r_control)
                    .bg(theme.inset)
                    .border_1()
                    .border_color(theme.line)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover).border_color(theme.line_strong))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.))
                    .flex_shrink_0()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.fork_thread(fork_tid.clone(), None, remote_host.clone(), window, cx);
                    }))
                    .child(
                        svg()
                            .path(IconName::GitCompare.path())
                            .size(px(13.))
                            .text_color(theme.text_muted),
                    )
                    .child(
                        div()
                            .text_size(px(theme.typo.caption_size))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child("分叉"),
                    ),
            )
        })
        // Close active remote view (immediately unsubscribes & evicts remote cache, M6-05/M6-06)
        .when(active_remote.is_some(), |header| {
            header.child(
                div()
                    .id("btn-close-remote-thread-view")
                    .h(px(28.))
                    .px(px(9.))
                    .rounded(theme.r_control)
                    .bg(theme.inset)
                    .border_1()
                    .border_color(theme.line)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.))
                    .flex_shrink_0()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.close_remote_thread_view(window, cx);
                    }))
                    .child(
                        svg()
                            .path(IconName::X.path())
                            .size(px(12.))
                            .text_color(theme.text_muted),
                    )
                    .child(
                        div()
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_muted)
                            .child("退出远程视图"),
                    ),
            )
        })
        // Right panel toggle button
        .child(
            div()
                .id("btn-toggle-right-panel")
                .h(px(32.))
                .px(if show_right_toggle_label {
                    px(10.)
                } else {
                    px(0.)
                })
                .when(!show_right_toggle_label, |el| el.w(px(32.)))
                .rounded(theme.r_control)
                .cursor_pointer()
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .gap(px(5.))
                .flex_shrink_0()
                .when(!metrics.right_panel_visible, |el| {
                    el.bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .hover(|s| s.bg(theme.hover))
                })
                .when(metrics.right_panel_visible, |el| {
                    el.hover(|s| s.bg(theme.hover))
                })
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_right_panel(window, cx);
                }))
                .child(
                    svg()
                        .path(right_toggle_icon.path())
                        .size(px(15.))
                        .text_color(theme.text_muted),
                )
                .when(show_right_toggle_label, |el| {
                    el.child(
                        div()
                            .text_size(px(theme.typo.ui_sm_size))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child("展开右栏"),
                    )
                }),
        )
        // Windows caption controls relocate here when right panel is collapsed
        .when(
            metrics.controls_slot == WindowControlsSlot::ThreadHeader,
            |header| {
                header
                    .child(div().w(px(1.)).h(px(16.)).bg(theme.line).mx(px(2.)))
                    .child(render_window_controls(theme, window))
            },
        )
}

#[allow(clippy::too_many_arguments)]
fn render_empty_state(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    composer: &Entity<TextareaState>,
    can_send: bool,
    draft_image_thumbnails: &BTreeMap<String, Arc<Image>>,
    is_submitting: bool,
    is_composing: bool,
    open_composer_menu: Option<ComposerPopupMenu>,
    turn_metrics: &workbench_core::model::TurnMetrics,
    workspace_name: &str,
    active_harness: HarnessKind,
    active_models: &[workbench_core::model::ModelOption],
    active_thinking_levels: &[workbench_core::model::ThinkingLevel],
    compact_toolbar: bool,
    status_left: String,
    status_right: String,
    window: &Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let active_ws_path = store
        .active_workspace()
        .map(|w| w.path.clone())
        .unwrap_or_default();
    let viewport = window.viewport_size();
    let is_short = f32::from(viewport.height) < 560.0;
    let is_narrow = f32::from(viewport.width) < 760.0;

    div()
        .id("workbench-empty-state")
        .relative()
        .flex_1()
        .min_h(px(0.))
        .px(px(if is_narrow { 14. } else { 28. }))
        .py(px(if is_short { 12. } else { 24. }))
        .flex()
        .flex_col()
        .items_center()
        .when(!is_short, |el| el.justify_center())
        .overflow_y_scroll()
        // Empty-state-only 4-corner ultra-faint 1px `+` precision crosshairs (`V4-05`).
        .child(render_empty_corner_crosshair(theme, true, true))
        .child(render_empty_corner_crosshair(theme, true, false))
        .child(render_empty_corner_crosshair(theme, false, true))
        .child(render_empty_corner_crosshair(theme, false, false))
        .child(
            div()
                .w_full()
                .max_w(px(680.))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(if is_short { 10. } else { 18. }))
                // Centered product emblem + title (`✧` + `许愿机`)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .w(px(44.))
                                .h(px(44.))
                                .rounded(theme.r_shell)
                                .bg(theme.ink)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    div()
                                        .text_size(px(20.))
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(theme.ink_fg)
                                        .child("✧"),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(22.))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child("许愿机"),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_size))
                                .text_color(theme.text_muted)
                                .child("选择工作区，告诉我你想完成什么。"),
                        ),
                )
                // Target Harness segmented pill selector (`Codex` / `Pi` / `agy`, M3-01)
                .child(
                    div()
                        .p(px(3.))
                        .rounded(theme.r_dock)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .children(
                            [HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy]
                                .into_iter()
                                .map(|target| {
                                let selected = active_harness == target;
                                div()
                                    .id(SharedString::from(format!(
                                        "empty-harness-{}",
                                        target.code()
                                    )))
                                    .h(px(28.))
                                    .px(px(14.))
                                    .rounded(theme.r_control)
                                    .cursor_pointer()
                                    .border_1()
                                    .border_color(if selected {
                                        theme.line_strong
                                    } else {
                                        theme.panel.opacity(0.0)
                                    })
                                    .when(selected, |el| el.bg(theme.panel))
                                    .when(!selected, |el| el.hover(|s| s.bg(theme.hover)))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.select_new_thread_harness(target, cx);
                                    }))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(5.))
                                    .child(
                                        svg()
                                            .path(IconName::Bot.path())
                                            .size(px(12.))
                                            .text_color(if selected {
                                                theme.text
                                            } else {
                                                theme.text_faint
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(theme.typo.ui_sm_size))
                                            .font_weight(if selected {
                                                gpui::FontWeight::SEMIBOLD
                                            } else {
                                                gpui::FontWeight::MEDIUM
                                            })
                                            .text_color(if selected {
                                                theme.text
                                            } else {
                                                theme.text_muted
                                            })
                                            .child(target.label()),
                                    )
                                }),
                        ),
                )
                // Local workspace selector pills
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .justify_center()
                                .gap(px(8.))
                                .children(store.workspaces.iter().map(|ws| {
                                    let is_selected = store.active_workspace_id == ws.id;
                                    let ws_id = ws.id.clone();
                                    div()
                                        .id(SharedString::from(format!("empty-ws-pick-{}", ws.id)))
                                        .h(px(32.))
                                        .px(px(11.))
                                        .rounded(theme.r_control)
                                        .cursor_pointer()
                                        .bg(if is_selected {
                                            theme.active
                                        } else {
                                            theme.raised
                                        })
                                        .border_1()
                                        .border_color(if is_selected {
                                            theme.line_strong
                                        } else {
                                            theme.line
                                        })
                                        .when(!is_selected, |el| el.hover(|s| s.bg(theme.hover)))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.select_workspace(ws_id.clone(), cx);
                                        }))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.))
                                        .child(
                                            svg()
                                                .path(if is_selected {
                                                    IconName::FolderOpen.path()
                                                } else {
                                                    IconName::Folder.path()
                                                })
                                                .size(px(13.))
                                                .text_color(if is_selected {
                                                    theme.text
                                                } else {
                                                    theme.text_faint
                                                }),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.ui_sm_size))
                                                .font_weight(if is_selected {
                                                    gpui::FontWeight::SEMIBOLD
                                                } else {
                                                    gpui::FontWeight::NORMAL
                                                })
                                                .text_color(if is_selected {
                                                    theme.text
                                                } else {
                                                    theme.text_muted
                                                })
                                                .child(ws.name.clone()),
                                        )
                                })
                                .chain(std::iter::once_with(|| {
                                    div()
                                        .id("btn-empty-pick-workspace")
                                        .h(px(32.))
                                        .px(px(11.))
                                        .rounded(theme.r_control)
                                        .cursor_pointer()
                                        .bg(if store.workspaces.is_empty() {
                                            theme.panel
                                        } else {
                                            theme.inset
                                        })
                                        .border_1()
                                        .border_color(if store.workspaces.is_empty() {
                                            theme.line_strong
                                        } else {
                                            theme.line
                                        })
                                        .hover(|s| s.bg(theme.hover))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.prompt_open_local_workspace(window, cx);
                                        }))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.))
                                        .child(
                                            svg()
                                                .path(IconName::FolderPlus.path())
                                                .size(px(13.))
                                                .text_color(theme.text_muted),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.ui_sm_size))
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(theme.text)
                                                .child(if store.workspaces.is_empty() {
                                                    "选择本地工作区目录…"
                                                } else {
                                                    "打开本地目录…"
                                                }),
                                        )
                                }))),
                        )
                        .when(store.workspaces.is_empty(), |col| {
                            col.child(
                                div()
                                    .id("btn-empty-open-projects")
                                    .px(px(8.))
                                    .py(px(3.))
                                    .rounded(theme.r_control)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_projects_panel(window, cx);
                                    }))
                                    .child(
                                        div()
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(theme.text_faint)
                                            .child("或点击手动输入目录路径"),
                                    ),
                            )
                        })
                        .when(!active_ws_path.is_empty(), |col| {
                            col.child(
                                div()
                                    .font(theme.fonts.mono_font.clone())
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_faint)
                                    .child(active_ws_path),
                            )
                        }),
                )
                // Centered composer card (same visual language as the bottom floating dock)
                .child(render_composer_card(
                    theme,
                    ComposerCardProps {
                        placement: ComposerPlacement::CenteredEmpty,
                        textarea: composer,
                        can_send,
                        is_running: false,
                        is_submitting,
                        is_composing,
                        workspace_name,
                        active_harness,
                        selected_model: store.selected_model(),
                        available_models: active_models,
                        thinking_level: store.thinking_level,
                        available_thinking_levels: active_thinking_levels,
                        open_menu: open_composer_menu,
                        references: store.draft_references_for(store.active_thread_id.as_deref()),
                        annotations: store.draft_annotations_for(store.active_thread_id.as_deref()),
                        images: store.draft_images_for(store.active_thread_id.as_deref()),
                        image_thumbnails: draft_image_thumbnails,
                        paired_peers: &store.paired_peers,
                        turn_metrics,
                        compact_toolbar,
                        status_left,
                        status_right,
                    },
                    window,
                    cx,
                )),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_thread_transcript_body(
    theme: &GpuiTheme,
    thread: &ThreadSummary,
    active_fork_info: Option<&ThreadForkInfo>,
    list_state: ListState,
    transcript_focus: FocusHandle,
    show_jump_to_bottom: bool,
    show_load_earlier: bool,
    archived_pages_remaining: usize,
    shell_weak: WeakEntity<WorkbenchShell>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let list_shell = shell_weak.clone();
    let running_summary = thread.state.running_summary().map(str::to_string);
    let completed_label = matches!(thread.state, ThreadRunState::Completed)
        .then(|| format!("回合已完成 · {}", thread.updated_label));
    let show_fork_empty_banner = thread.transcript.is_empty() && active_fork_info.is_some();

    div()
        .id("workbench-thread-transcript-shell")
        .relative()
        .flex_1()
        .min_h(px(0.))
        .flex()
        .flex_col()
        .track_focus(&transcript_focus)
        .when(show_fork_empty_banner, |shell_div| {
            let fork = active_fork_info.expect("checked is_some");
            let mode_desc = match fork.fork_mode {
                ForkMode::Native => {
                    "已通过底层原生协议创建独立分叉分支，此处仅保存分叉后的新消息，不会重复复制原会话历史。"
                }
                ForkMode::ExcerptFallback => {
                    "当前运行时不支持原生分叉，已降级为「摘录新建」并预填分叉点上下文摘录，你可以编辑后直接发送。"
                }
            };
            shell_div.child(
                div()
                    .id("fork-empty-origin-card")
                    .mx_auto()
                    .mt(px(28.))
                    .px(px(16.))
                    .py(px(12.))
                    .w_full()
                    .max_w(px(640.))
                    .rounded(theme.r_shell)
                    .bg(theme.inset)
                    .border_1()
                    .border_color(theme.line)
                    .flex()
                    .flex_col()
                    .gap(px(5.))
                    .child(
                        div()
                            .text_size(px(theme.typo.ui_sm_size))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child(format!(
                                "{} · {}",
                                fork.fork_mode.label(),
                                format_fork_origin_summary(fork)
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_muted)
                            .child(mode_desc),
                    )
                    .child(
                        div()
                            .text_size(px(theme.typo.ui_sm_size))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.signal_pending_ink)
                            .child(format!("注意：{FORK_DISK_DISCLAIMER}。")),
                    ),
            )
        })
        // Virtualized variable-height list: only builds elements around the visible viewport
        .child(
            list(list_state, move |ix, _window, cx| {
                let Some(shell_entity) = list_shell.upgrade() else {
                    return div().into_any_element();
                };
                let theme = cx.global::<GpuiTheme>().clone();

                // Read lightweight snapshot data first so we never nest `read` + `update` on `shell_entity`.
                let row_data = {
                    let shell_ref = shell_entity.read(cx);
                    let Some(active_thread) = shell_ref.store().active_display_thread() else {
                        return div().into_any_element();
                    };
                    let Some(item) = active_thread.transcript.get(ix) else {
                        return div().into_any_element();
                    };
                    let anchor_annotations: Vec<DraftAnnotation> = match item {
                        TranscriptItem::AssistantMessage {
                            id,
                            is_streaming: false,
                            ..
                        } => resolve_assistant_annotation_context(&active_thread.transcript, id)
                            .to_vec(),
                        _ => Vec::new(),
                    };
                    let question_input = item
                        .interaction_id()
                        .and_then(|id| shell_ref.question_input_for(id));
                    let question_textarea = item
                        .interaction_id()
                        .and_then(|id| shell_ref.question_textarea_for(id));
                    let remote_host_label = shell_ref
                        .store()
                        .active_remote_thread()
                        .map(|r| r.host_display_name.clone());
                    let is_search_target = shell_ref
                        .store()
                        .active_search_jump
                        .as_ref()
                        .is_some_and(|jump| {
                            jump.thread_id == active_thread.id && jump.item_id == item.id()
                        });
                    (
                        active_thread.id.clone(),
                        item.clone(),
                        shell_ref.store().paired_peers.clone(),
                        shell_ref.store().focused_interaction_id.clone(),
                        is_search_target,
                        remote_host_label,
                        shell_ref.copied_feedback_key().map(str::to_string),
                        anchor_annotations,
                        question_input,
                        question_textarea,
                        ix == 0,
                        ix + 1 == active_thread.transcript.len(),
                    )
                };

                let (
                    thread_id,
                    item,
                    paired_peers,
                    focused_interaction_id,
                    is_search_target,
                    remote_host_label,
                    copied_key,
                    anchor_annotations,
                    question_input,
                    question_textarea,
                    is_first,
                    is_last,
                ) = row_data;

                // Lazily obtain / sync `Entity<TextViewState>` and bounded thumbnails for User messages.
                let (text_view_state, referenced_anchor_indices, user_image_thumbs) = match &item {
                    TranscriptItem::UserMessage {
                        id,
                        content,
                        images,
                        ..
                    } => {
                        let (tv, thumbs) = shell_entity.update(cx, |this, cx| {
                            let tv = if !content.is_empty() {
                                Some(this.ensure_message_text_view(
                                    &thread_id, id, content, false, 0, cx,
                                ))
                            } else {
                                None
                            };
                            let thumbs: Vec<Option<Arc<Image>>> = images
                                .iter()
                                .map(|att| this.ensure_thread_thumbnail(att))
                                .collect();
                            (tv, thumbs)
                        });
                        (tv, Vec::new(), thumbs)
                    }
                    TranscriptItem::AssistantMessage {
                        id,
                        content,
                        is_streaming,
                        ..
                    } => {
                        let max_idx = anchor_annotations.len();
                        let (tv, refs) = shell_entity.update(cx, |this, cx| {
                            let tv = this.ensure_message_text_view(
                                &thread_id,
                                id,
                                content,
                                *is_streaming,
                                max_idx,
                                cx,
                            );
                            let refs = this.referenced_anchor_indices_for(id);
                            (tv, refs)
                        });
                        (Some(tv), refs, Vec::new())
                    }
                    _ => (None, Vec::new(), Vec::new()),
                };

                render_virtual_transcript_row(
                    &theme,
                    &thread_id,
                    &item,
                    &paired_peers,
                    focused_interaction_id.as_deref(),
                    is_search_target,
                    remote_host_label.as_deref(),
                    copied_key.as_deref(),
                    text_view_state,
                    &user_image_thumbs,
                    &anchor_annotations,
                    &referenced_anchor_indices,
                    question_input,
                    question_textarea,
                    is_first,
                    is_last,
                    list_shell.clone(),
                )
            })
            .flex_1()
            .min_h(px(0.))
            .w_full(),
        )
        // Slim turn status strip above the composer dock (keeps ListState 1:1 with transcript items)
        .when(running_summary.is_some() || completed_label.is_some(), |col| {
            col.child(
                div()
                    .px(px(26.))
                    .pt(px(4.))
                    .pb(px(2.))
                    .flex_shrink_0()
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .w_full()
                            .max_w(px(760.))
                            .when_some(running_summary.clone(), |strip, action| {
                                strip.child(render_running_footer(theme, &action))
                            })
                            .when_some(completed_label.clone(), |strip, label| {
                                strip.child(render_completed_footer(theme, &label))
                            }),
                    ),
            )
        })
        // Top overlay pill for upward history pagination (preserves scroll anchor on prepend)
        .when(show_load_earlier, |container| {
            container.child(
                div()
                    .absolute()
                    .top(px(10.))
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .id("btn-load-earlier-history")
                            .h(px(30.))
                            .px(px(12.))
                            .rounded(theme.r_control)
                            .bg(theme.floating)
                            .border_1()
                            .border_color(theme.line_strong)
                            .shadow(theme.sh_floating.clone())
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .hover(|s| s.bg(theme.hover))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.load_earlier_history(cx);
                            }))
                            .child(
                                svg()
                                    .path(IconName::RotateCcw.path())
                                    .size(px(12.))
                                    .text_color(theme.text_muted),
                            )
                            .child(
                                div()
                                    .font_features(theme.tabular_nums())
                                    .text_size(px(theme.typo.caption_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child(format!(
                                        "加载更早历史（还有 {archived_pages_remaining} 页）"
                                    )),
                            ),
                    ),
            )
        })
        // Floating "回到底部" button directly above the composer dock when scrolled off tail
        .when(show_jump_to_bottom, |container| {
            container.child(
                div()
                    .absolute()
                    .bottom(px(12.))
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .id("btn-jump-to-bottom")
                            .h(px(32.))
                            .px(px(13.))
                            .rounded(theme.r_control)
                            .bg(theme.floating)
                            .border_1()
                            .border_color(theme.line_strong)
                            .shadow(theme.sh_floating.clone())
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .hover(|s| s.bg(theme.hover))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.jump_transcript_to_bottom(cx);
                            }))
                            .child(
                                svg()
                                    .path(IconName::ArrowDown.path())
                                    .size(px(13.))
                                    .text_color(theme.text),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child("回到底部"),
                            ),
                    ),
            )
        })
}

#[allow(clippy::too_many_arguments)]
fn render_virtual_transcript_row(
    theme: &GpuiTheme,
    thread_id: &str,
    item: &TranscriptItem,
    paired_peers: &[PairedPeerRecord],
    focused_interaction_id: Option<&str>,
    is_search_target: bool,
    remote_host_label: Option<&str>,
    copied_key: Option<&str>,
    text_view_state: Option<Entity<TextViewState>>,
    user_image_thumbs: &[Option<Arc<Image>>],
    anchor_annotations: &[DraftAnnotation],
    referenced_anchor_indices: &[usize],
    question_input: Option<Entity<InputState>>,
    question_textarea: Option<Entity<TextareaState>>,
    is_first: bool,
    is_last: bool,
    shell: WeakEntity<WorkbenchShell>,
) -> AnyElement {
    let top_pad = if is_first { px(18.) } else { px(0.) };
    let bottom_pad = if is_last { px(24.) } else { px(16.) };

    div()
        .w_full()
        .px(px(26.))
        .pt(top_pad)
        .pb(bottom_pad)
        .flex()
        .justify_center()
        .child(
            div()
                .w_full()
                .max_w(px(760.))
                .child(render_transcript_item(
                    theme,
                    thread_id,
                    item,
                    paired_peers,
                    focused_interaction_id,
                    is_search_target,
                    remote_host_label,
                    copied_key,
                    text_view_state,
                    user_image_thumbs,
                    anchor_annotations,
                    referenced_anchor_indices,
                    question_input,
                    question_textarea,
                    shell,
                )),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_transcript_item(
    theme: &GpuiTheme,
    thread_id: &str,
    item: &TranscriptItem,
    paired_peers: &[PairedPeerRecord],
    focused_interaction_id: Option<&str>,
    is_search_target: bool,
    remote_host_label: Option<&str>,
    copied_key: Option<&str>,
    text_view_state: Option<Entity<TextViewState>>,
    user_image_thumbs: &[Option<Arc<Image>>],
    anchor_annotations: &[DraftAnnotation],
    referenced_anchor_indices: &[usize],
    question_input: Option<Entity<InputState>>,
    question_textarea: Option<Entity<TextareaState>>,
    shell: WeakEntity<WorkbenchShell>,
) -> AnyElement {
    match item {
        TranscriptItem::UserMessage {
            id,
            content,
            timestamp,
            references,
            annotations,
            images,
        } => render_user_message(
            theme,
            thread_id,
            id,
            content,
            timestamp,
            references,
            annotations,
            images,
            user_image_thumbs,
            paired_peers,
            text_view_state,
            is_search_target,
            remote_host_label.is_none(),
            copied_key,
            shell,
        )
        .into_any_element(),
        TranscriptItem::AssistantMessage {
            id,
            content,
            timestamp,
            is_streaming,
            ..
        } => render_assistant_message(
            theme,
            thread_id,
            id,
            content,
            timestamp,
            *is_streaming,
            text_view_state,
            anchor_annotations,
            referenced_anchor_indices,
            is_search_target,
            remote_host_label.is_none(),
            copied_key,
            shell,
        )
        .into_any_element(),
        TranscriptItem::ToolCall(record) => {
            render_tool_call_card(theme, thread_id, record, shell).into_any_element()
        }
        TranscriptItem::Interaction { card, .. } => {
            let is_focused = focused_interaction_id == Some(card.id.as_str());
            render_interaction_card(
                theme,
                thread_id,
                card,
                is_focused,
                remote_host_label,
                question_input,
                question_textarea,
                shell,
            )
            .into_any_element()
        }
        TranscriptItem::SystemNotice {
            content, timestamp, ..
        } => render_system_notice(theme, content, timestamp).into_any_element(),
    }
}

fn render_system_notice(theme: &GpuiTheme, content: &str, timestamp: &str) -> impl IntoElement {
    div()
        .w_full()
        .px(px(12.))
        .py(px(8.))
        .rounded(theme.r_control)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(7.))
                .child(
                    svg()
                        .path(IconName::CircleAlert.path())
                        .size(px(13.))
                        .flex_shrink_0()
                        .text_color(theme.text_faint),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.ui_sm_size))
                        .text_color(theme.text_muted)
                        .child(content.to_string()),
                ),
        )
        .child(
            div()
                .font_features(theme.tabular_nums())
                .text_size(px(10.5))
                .text_color(theme.text_faint)
                .flex_shrink_0()
                .child(timestamp.to_string()),
        )
}

/// Renders one ultra-faint 1px `+` precision crosshair mark strictly in a corner of the empty-state canvas (`V4-05`).
fn render_empty_corner_crosshair(
    theme: &GpuiTheme,
    top: bool,
    left: bool,
) -> impl IntoElement {
    let color = theme.line.opacity(0.85);
    let mut anchor = div()
        .absolute()
        .w(px(9.))
        .h(px(9.));
    anchor = if top {
        anchor.top(px(14.))
    } else {
        anchor.bottom(px(14.))
    };
    anchor = if left {
        anchor.left(px(14.))
    } else {
        anchor.right(px(14.))
    };

    anchor
        .child(
            div()
                .absolute()
                .left(px(0.))
                .top(px(4.))
                .w(px(9.))
                .h(px(1.))
                .bg(color),
        )
        .child(
            div()
                .absolute()
                .left(px(4.))
                .top(px(0.))
                .w(px(1.))
                .h(px(9.))
                .bg(color),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_user_message(
    theme: &GpuiTheme,
    thread_id: &str,
    item_id: &str,
    content: &str,
    timestamp: &str,
    references: &[ThreadReference],
    annotations: &[DraftAnnotation],
    images: &[workbench_core::model::ImageAttachment],
    image_thumbs: &[Option<Arc<Image>>],
    paired_peers: &[PairedPeerRecord],
    text_view_state: Option<Entity<TextViewState>>,
    is_search_target: bool,
    allow_fork: bool,
    copied_key: Option<&str>,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let feedback_key = format!("msg:{item_id}");
    let copied = copied_key == Some(feedback_key.as_str());

    div()
        .w_full()
        .flex()
        .flex_row()
        .justify_end()
        .child(
            div()
                .max_w(px(580.))
                .px(px(14.))
                .py(px(10.))
                .rounded(theme.r_shell)
                .bg(if is_search_target {
                    theme.caution.opacity(0.09)
                } else {
                    theme.raised
                })
                .border_1()
                .border_color(if is_search_target {
                    theme.search_match_border()
                } else {
                    theme.line
                })
                .flex()
                .flex_col()
                .gap(px(6.))
                .when(!references.is_empty(), |bubble| {
                    bubble.child(render_readonly_reference_chips(
                        theme,
                        item_id,
                        references,
                        paired_peers,
                    ))
                })
                .when(!annotations.is_empty(), |bubble| {
                    bubble.child(render_readonly_user_annotations(
                        theme,
                        item_id,
                        annotations,
                        shell.clone(),
                    ))
                })
                .when(!images.is_empty(), |bubble| {
                    bubble.child(render_user_message_images(
                        theme,
                        item_id,
                        images,
                        image_thumbs,
                    ))
                })
                .when_some(text_view_state, |bubble, tv_state| {
                    bubble.child(
                        div()
                            .w_full()
                            .text_size(px(theme.typo.ui_size))
                            .line_height(px(theme.typo.ui_line_height))
                            .text_color(theme.text)
                            .child(
                                TextView::new(&tv_state)
                                    .selectable(true)
                                    .scrollable(false)
                                    .style(theme.markdown_text_view_style()),
                            ),
                    )
                })
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .gap(px(8.))
                        .child(
                            div()
                                .font_features(theme.tabular_nums())
                                .text_size(px(10.5))
                                .text_color(theme.text_faint)
                                .child(timestamp.to_string()),
                        )
                        .child(render_message_copy_button(
                            theme,
                            item_id,
                            feedback_key,
                            content.to_string(),
                            copied,
                            shell.clone(),
                        ))
                        .when(allow_fork, |row| {
                            row.child(render_message_fork_button(
                                theme,
                                thread_id,
                                item_id,
                                shell.clone(),
                            ))
                        }),
                ),
        )
}

fn render_user_message_images(
    theme: &GpuiTheme,
    item_id: &str,
    images: &[workbench_core::model::ImageAttachment],
    image_thumbs: &[Option<Arc<Image>>],
) -> impl IntoElement {
    div()
        .id(SharedString::from(format!("user-msg-images-{item_id}")))
        .w_full()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap(px(8.))
        .children(images.iter().enumerate().map(|(idx, att)| {
            let thumb = image_thumbs.get(idx).and_then(|o| o.clone());
            let caption = format!("{}×{} · {}", att.width, att.height, att.format_size());
            let name = att.display_name();

            div()
                .id(SharedString::from(format!("user-msg-img-{item_id}-{idx}")))
                .rounded(theme.r_control)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line)
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(match thumb {
                    Some(thumb_img) => div()
                        .w(px(136.))
                        .h(px(96.))
                        .bg(theme.bg)
                        .overflow_hidden()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            img(thumb_img)
                                .w(px(136.))
                                .h(px(96.))
                                .object_fit(ObjectFit::Cover),
                        ),
                    None => div()
                        .w(px(136.))
                        .h(px(64.))
                        .px(px(8.))
                        .bg(theme.inset)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(theme.text_faint)
                                .child(format!("附件缺失 · {name}")),
                        ),
                })
                .child(
                    div()
                        .px(px(6.))
                        .py(px(3.))
                        .max_w(px(136.))
                        .text_size(px(10.))
                        .text_color(theme.text_faint)
                        .truncate()
                        .child(caption),
                )
        }))
}

fn render_readonly_user_annotations(
    theme: &GpuiTheme,
    item_id: &str,
    annotations: &[DraftAnnotation],
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    div()
        .id(SharedString::from(format!("user-msg-anns-{item_id}")))
        .w_full()
        .flex()
        .flex_col()
        .gap(px(4.))
        .children(annotations.iter().enumerate().map(|(idx, ann)| {
            let num = idx + 1;
            let quote = ann.compact_quote(42);
            let note = ann.compact_note(72);
            let ann_clone = ann.clone();
            let shell = shell.clone();
            div()
                .id(SharedString::from(format!(
                    "user-msg-ann-card-{item_id}-{idx}"
                )))
                .px(px(8.))
                .py(px(5.))
                .rounded(theme.r_control)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line)
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    GlobalState::suppress_text_selection(cx);
                    cx.stop_propagation();
                })
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    let _ = shell.update(cx, |this, cx| {
                        this.jump_to_annotation_target(&ann_clone, cx);
                    });
                })
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .min_w(px(0.))
                        .child(
                            div()
                                .px(px(4.))
                                .h(px(15.))
                                .rounded(theme.r_chip)
                                .bg(theme.panel)
                                .border_1()
                                .border_color(theme.line)
                                .flex()
                                .items_center()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .font_features(theme.tabular_nums())
                                        .text_size(px(9.5))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text_muted)
                                        .child(format!("#{num}")),
                                ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .truncate()
                                .child(format!("「{quote}」")),
                        ),
                )
                .when(!note.is_empty(), |card| {
                    card.child(
                        div()
                            .text_size(px(theme.typo.ui_sm_size))
                            .text_color(theme.text)
                            .truncate()
                            .child(note),
                    )
                })
        }))
}

fn render_readonly_reference_chips(
    theme: &GpuiTheme,
    item_id: &str,
    references: &[ThreadReference],
    paired_peers: &[PairedPeerRecord],
) -> impl IntoElement {
    div()
        .id(SharedString::from(format!("user-msg-refs-{item_id}")))
        .w_full()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(5.))
        .children(references.iter().enumerate().map(|(idx, reference)| {
            let short_title = format_reference_chip_title(&reference.title);
            let remote_host_tag = format_reference_host_tag(reference, paired_peers);

            div()
                .id(SharedString::from(format!(
                    "user-msg-ref-chip-{item_id}-{idx}"
                )))
                .h(px(22.))
                .px(px(6.))
                .max_w(px(320.))
                .rounded(theme.r_control)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.))
                .when_some(remote_host_tag, |chip, host_tag| {
                    chip.child(
                        div()
                            .px(px(4.))
                            .h(px(15.))
                            .rounded(theme.r_chip)
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line)
                            .flex()
                            .items_center()
                            .flex_shrink_0()
                            .child(
                                div()
                                    .text_size(px(9.5))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.text_muted)
                                    .child(host_tag),
                            ),
                    )
                })
                .child(
                    div()
                        .px(px(4.))
                        .h(px(15.))
                        .rounded(theme.r_chip)
                        .bg(theme.panel)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .items_center()
                        .flex_shrink_0()
                        .child(
                            div()
                                .text_size(px(9.5))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text_muted)
                                .child(reference.harness.label()),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .truncate()
                        .child(short_title),
                )
        }))
}

#[allow(clippy::too_many_arguments)]
fn render_assistant_message(
    theme: &GpuiTheme,
    thread_id: &str,
    item_id: &str,
    raw_content: &str,
    timestamp: &str,
    is_streaming: bool,
    text_view_state: Option<Entity<TextViewState>>,
    anchor_annotations: &[DraftAnnotation],
    referenced_anchor_indices: &[usize],
    is_search_target: bool,
    allow_fork: bool,
    copied_key: Option<&str>,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let feedback_key = format!("msg:{item_id}");
    let copied = copied_key == Some(feedback_key.as_str());
    let link_shell = shell.clone();
    let code_shell = shell.clone();
    let code_item_id = item_id.to_string();

    div()
        .w_full()
        .when(is_search_target, |el| {
            el.px(px(10.))
                .py(px(8.))
                .rounded(theme.r_md)
                .bg(theme.caution.opacity(0.08))
                .border_1()
                .border_color(theme.search_match_border())
        })
        .flex()
        .flex_col()
        .gap(px(8.))
        // Continuous frameless Markdown rendered via `gpui-component` `TextView` (`V3-11`):
        // supports arbitrary cross-paragraph, cross-list, cross-code-block, and cross-message selection.
        .when_some(text_view_state, |col, tv_state| {
            col.child(
                div()
                    .w_full()
                    .text_size(px(theme.typo.prose_size))
                    .line_height(px(theme.typo.prose_line_height_dip()))
                    .text_color(theme.text)
                    .child(
                        TextView::new(&tv_state)
                            .selectable(true)
                            .scrollable(false)
                            .style(theme.markdown_text_view_style())
                            .code_block_actions(move |block, _window, cx| {
                                let theme = cx.global::<GpuiTheme>();
                                let code_text = block.code().to_string();
                                let fb_key = format!(
                                    "code:{code_item_id}:{}",
                                    code_text.len()
                                );
                                let is_copied = code_shell
                                    .upgrade()
                                    .is_some_and(|sh| sh.read(cx).copied_feedback_key() == Some(fb_key.as_str()));
                                let click_shell = code_shell.clone();
                                div()
                                    .id("btn-tv-copy-code")
                                    .h(px(22.))
                                    .px(px(7.))
                                    .rounded(theme.r_control)
                                    .bg(if is_copied {
                                        theme.signal_success.opacity(0.12)
                                    } else {
                                        theme.panel.opacity(0.92)
                                    })
                                    .border_1()
                                    .border_color(if is_copied {
                                        theme.signal_success.opacity(0.42)
                                    } else {
                                        theme.line
                                    })
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        GlobalState::suppress_text_selection(cx);
                                        cx.stop_propagation();
                                    })
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        let _ = click_shell.update(cx, |this, cx| {
                                            this.copy_text_to_clipboard(
                                                fb_key.clone(),
                                                code_text.clone(),
                                                cx,
                                            );
                                        });
                                    })
                                    .child(
                                        svg()
                                            .path(if is_copied {
                                                IconName::Check.path()
                                            } else {
                                                IconName::Copy.path()
                                            })
                                            .size(px(11.))
                                            .text_color(if is_copied {
                                                theme.good_ink
                                            } else {
                                                theme.text_muted
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(if is_copied {
                                                theme.good_ink
                                            } else {
                                                theme.text_muted
                                            })
                                            .child(if is_copied { "已复制" } else { "复制代码" }),
                                    )
                            })
                            .on_link_click(move |url, _event, _window, cx| {
                                if let Some((assistant_id, anchor_idx)) =
                                    parse_workbench_anchor_url(url.as_ref())
                                {
                                    let aid = assistant_id.to_string();
                                    let _ = link_shell.update(cx, |this, cx| {
                                        this.jump_to_message_annotation_anchor(
                                            &aid, anchor_idx, cx,
                                        );
                                    });
                                } else {
                                    cx.open_url(url.as_ref());
                                }
                            }),
                    ),
            )
        })
        // Subtle action strip under the message: timestamp + streaming indicator + copy + anchor jump pills
        .child(
            div()
                .pt(px(2.))
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .font_features(theme.tabular_nums())
                        .text_size(px(10.5))
                        .text_color(theme.text_faint)
                        .child(timestamp.to_string()),
                )
                .when(is_streaming, |row| {
                    row.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.))
                            .child(
                                div()
                                    .w(px(6.))
                                    .h(px(6.))
                                    .rounded_full()
                                    .bg(theme.signal_running),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(theme.signal_running_ink)
                                    .child("流式输出中"),
                            ),
                    )
                })
                .child(render_message_copy_button(
                    theme,
                    item_id,
                    feedback_key,
                    raw_content.to_string(),
                    copied,
                    shell.clone(),
                ))
                .when(!is_streaming && allow_fork, |row| {
                    row.child(render_message_fork_button(
                        theme,
                        thread_id,
                        item_id,
                        shell.clone(),
                    ))
                })
                .when(
                    !is_streaming && !referenced_anchor_indices.is_empty() && !anchor_annotations.is_empty(),
                    |row| {
                        row.child(render_anchor_jump_pills(
                            theme,
                            item_id,
                            referenced_anchor_indices,
                            anchor_annotations,
                            shell,
                        ))
                    },
                ),
        )
}

fn render_message_copy_button(
    theme: &GpuiTheme,
    item_id: &str,
    feedback_key: String,
    payload: String,
    copied: bool,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    div()
        .id(SharedString::from(format!("btn-copy-msg-{item_id}")))
        .h(px(22.))
        .px(px(7.))
        .rounded(theme.r_sm)
        .cursor_pointer()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.))
        .when(copied, |el| el.bg(theme.good.opacity(0.12)))
        .when(!copied, |el| el.hover(|s| s.bg(theme.hover)))
        .on_click(move |_, _window, cx| {
            cx.stop_propagation();
            let _ = shell.update(cx, |this, cx| {
                this.copy_text_to_clipboard(feedback_key.clone(), payload.clone(), cx);
            });
        })
        .child(
            svg()
                .path(if copied {
                    IconName::Check.path()
                } else {
                    IconName::Copy.path()
                })
                .size(px(11.))
                .text_color(if copied {
                    theme.good_ink
                } else {
                    theme.text_faint
                }),
        )
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(if copied {
                    theme.good_ink
                } else {
                    theme.text_faint
                })
                .child(if copied { "已复制" } else { "复制" }),
        )
}

fn render_message_fork_button(
    theme: &GpuiTheme,
    thread_id: &str,
    item_id: &str,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let tid = thread_id.to_string();
    let mid = item_id.to_string();
    div()
        .id(SharedString::from(format!("btn-fork-from-msg-{item_id}")))
        .h(px(22.))
        .px(px(7.))
        .rounded(theme.r_xs)
        .cursor_pointer()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.))
        .hover(|s| s.bg(theme.hover))
        .on_click(move |_, window, cx| {
            let _ = shell.update(cx, |this, cx| {
                this.fork_thread(tid.clone(), Some(mid.clone()), None, window, cx);
            });
        })
        .child(
            svg()
                .path(IconName::GitCompare.path())
                .size(px(11.))
                .text_color(theme.text_faint),
        )
        .child(
            div()
                .text_size(px(10.5))
                .text_color(theme.text_faint)
                .child("从此分叉"),
        )
}

fn render_running_footer(theme: &GpuiTheme, action: &str) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .child(
            div()
                .w(px(7.))
                .h(px(7.))
                .rounded_full()
                .bg(theme.signal_running)
                .flex_shrink_0(),
        )
        .child(
            div()
                .text_size(px(theme.typo.ui_sm_size))
                .text_color(theme.text_muted)
                .truncate()
                .child(format!("工作中… {action}")),
        )
}

fn render_completed_footer(theme: &GpuiTheme, label: &str) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .child(
            svg()
                .path(IconName::CircleCheck.path())
                .size(px(13.))
                .text_color(theme.signal_success),
        )
        .child(
            div()
                .font_features(theme.tabular_nums())
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_faint)
                .child(label.to_string()),
        )
}
