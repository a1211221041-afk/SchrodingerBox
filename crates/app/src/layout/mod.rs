//! Three-column adaptive workbench shell hosting sidebar, center thread sheet
//! (virtualized transcript + reading anchor + selection/copy), interactive right-panel
//! left-edge resizer, and right panel sheet.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use gpui::{
    AppContext as _, ClipboardItem, Context, CursorStyle, Entity, Focusable as _,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, Render, Styled, Subscription, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::input::{InputEvent, InputState, TextareaState};
use workbench_core::layout::{
    LayoutState, OUTER_GAP, RIGHT_PANEL_DEFAULT_WIDTH, RightPanelTab,
};
use workbench_core::model::{
    InteractionPayload, SelectionBlockKey, SidebarNavTab, StreamBatchFlush, TranscriptItem,
    TranscriptSelection, WorkbenchStore,
};
use workbench_core::theme::ThemeMode;

use crate::right_panel::{RightPanelRenderProps, render_right_panel};
use crate::sidebar::{SidebarRenderProps, render_sidebar};
use crate::theme::{GpuiTheme, apply_theme_mode};
use crate::thread::{ThreadSheetProps, TranscriptController, render_thread_sheet};
use crate::window::LaunchConfig;

const TAB_SLIDE_DURATION: Duration = Duration::from_millis(180);
const REPLAY_TOKEN_INTERVAL: Duration = Duration::from_millis(16); // ~60 token/s M0 replay cadence

const M0_REPLAY_STREAM_CHUNKS: &[&str] = &[
    "## 60 token/s 批量流式回放校验\n\n",
    "当前增量通过 ",
    "`StreamDeltaBatcher` ",
    "按 `32ms` 时间窗合并提交，",
    "在 **AtBottom** 状态下自动贴底；",
    "若你向上滚动查阅历史，",
    "阅读锚点会立即切换为 `Detached` ",
    "并锁定当前位置，",
    "输入坞上方浮现「回到底部」按钮。\n\n",
    "```rust\n",
    "fn verify_batch_invariant(chunks: usize) -> bool {\n",
    "    // 多行 UTF-8 中文缩进与已有选区在流式追加时保持完整\n",
    "    chunks > 0\n",
    "}\n",
    "```\n\n",
    "回放完成：历史选区与代码块独立复制均保持稳定。",
];

struct TabSlideAnim {
    from: f32,
    to: f32,
    started_at: Instant,
}

pub struct WorkbenchShell {
    theme_mode: ThemeMode,
    layout: LayoutState,
    store: WorkbenchStore,
    transcript: TranscriptController,
    search_input: Entity<InputState>,
    workspace_path_input: Entity<InputState>,
    composer_textarea: Entity<TextareaState>,
    question_inputs: BTreeMap<String, Entity<InputState>>,
    collapsed_diff_files: BTreeSet<String>,
    resizing_right: bool,
    tab_anim: Option<TabSlideAnim>,
    _subscriptions: Vec<Subscription>,
}

impl WorkbenchShell {
    pub fn new(config: &LaunchConfig, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut layout = LayoutState::new(config.chrome_mode);
        layout.sidebar_open = !config.sidebar_collapsed;
        layout.right_panel_override = config.right_panel_override;
        layout.right_panel_tab = config.initial_tab;

        let store = WorkbenchStore::with_demo_data();
        let initial_thread_id = store.active_thread_id.clone();
        let initial_count = store.active_thread().map_or(0, |t| t.transcript.len());
        let transcript =
            TranscriptController::new(initial_thread_id, initial_count, cx.weak_entity(), cx);

        let search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("按标题搜索会话…")
                .clean_on_escape()
        });
        let workspace_path_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(r"输入本地路径，如 D:\Projects\demo")
                .clean_on_escape()
        });
        let composer_textarea = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("输入任务或指令…")
                .auto_grow(2, 6)
                .submit_on_enter(true)
        });

        let mut subscriptions = vec![
            cx.subscribe_in(&search_input, window, |this, state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    let query = state.read(cx).value().to_string();
                    this.store.set_search_query(query);
                    cx.notify();
                }
            }),
            cx.subscribe_in(
                &workspace_path_input,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => cx.notify(),
                    InputEvent::PressEnter { .. } => this.submit_local_workspace(window, cx),
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &composer_textarea,
                window,
                |this, state, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => {
                        let text = state.read(cx).value().to_string();
                        let active_id = this.store.active_thread_id.clone();
                        this.store.set_draft(active_id.as_deref(), text);
                        cx.notify();
                    }
                    InputEvent::PressEnter { shift: false, .. } => {
                        this.submit_composer(window, cx);
                    }
                    InputEvent::Focus | InputEvent::Blur => cx.notify(),
                    _ => {}
                },
            ),
        ];

        // Provision real InputState entities for any pending structured question cards that accept custom text.
        let mut question_inputs = BTreeMap::new();
        for thread in &store.threads {
            for item in &thread.transcript {
                if let TranscriptItem::Interaction { card, .. } = item
                    && card.is_pending()
                    && let InteractionPayload::Question(detail) = &card.payload
                    && detail.allow_free_text
                {
                    let placeholder = detail
                        .free_text_placeholder
                        .clone()
                        .unwrap_or_else(|| "输入补充说明（可选）…".into());
                    let initial_text = detail.draft_free_text.clone();
                    let input_entity = cx.new(|cx| {
                        let mut state = InputState::new(window, cx)
                            .placeholder(placeholder)
                            .clean_on_escape();
                        if !initial_text.is_empty() {
                            state.set_value(initial_text, window, cx);
                        }
                        state
                    });
                    let thread_id = thread.id.clone();
                    let interaction_id = card.id.clone();
                    subscriptions.push(cx.subscribe_in(
                        &input_entity,
                        window,
                        move |this, state, event: &InputEvent, _, cx| match event {
                            InputEvent::Change => {
                                let text = state.read(cx).value().to_string();
                                this.store.set_question_free_text(
                                    &thread_id,
                                    &interaction_id,
                                    text,
                                );
                                cx.notify();
                            }
                            InputEvent::PressEnter { .. } => {
                                this.submit_question(
                                    thread_id.clone(),
                                    interaction_id.clone(),
                                    cx,
                                );
                            }
                            _ => {}
                        },
                    ));
                    question_inputs.insert(card.id.clone(), input_entity);
                }
            }
        }

        let shell = Self {
            theme_mode: config.theme,
            layout,
            store,
            transcript,
            search_input,
            workspace_path_input,
            composer_textarea,
            question_inputs,
            collapsed_diff_files: BTreeSet::new(),
            resizing_right: false,
            tab_anim: None,
            _subscriptions: subscriptions,
        };

        // Optional M0 60-token/s streaming replay driver (`--replay-stream`) for live QA.
        if std::env::args().any(|arg| arg == "--replay-stream") {
            shell.spawn_m0_replay_stream(cx);
        }

        shell
    }

    pub fn store(&self) -> &WorkbenchStore {
        &self.store
    }

    pub fn transcript_selection(&self) -> Option<&TranscriptSelection> {
        self.transcript.selection.as_ref()
    }

    pub fn copied_feedback_key(&self) -> Option<&str> {
        self.transcript.copied_feedback_key()
    }

    pub fn question_input_for(&self, interaction_id: &str) -> Option<Entity<InputState>> {
        self.question_inputs.get(interaction_id).cloned()
    }

    fn spawn_m0_replay_stream(&self, cx: &mut Context<Self>) {
        let Some(thread_id) = self.store.active_thread_id.clone() else {
            return;
        };
        let item_id = format!("{thread_id}-replay-stream");
        cx.spawn(async move |weak, cx| {
            for chunk in M0_REPLAY_STREAM_CHUNKS {
                cx.background_executor().timer(REPLAY_TOKEN_INTERVAL).await;
                let updated = weak.update(cx, |this, cx| {
                    this.enqueue_stream_delta(&thread_id, &item_id, chunk, cx);
                });
                if updated.is_err() {
                    return;
                }
            }
            let _ = weak.update(cx, |this, cx| {
                this.finish_stream_item(&thread_id, &item_id, cx);
            });
        })
        .detach();
    }

    /// Feeds a high-frequency token delta into `StreamDeltaBatcher` and commits coalesced
    /// batches to the tail assistant message without rebuilding earlier rows or selection state.
    pub fn enqueue_stream_delta(
        &mut self,
        thread_id: &str,
        item_id: &str,
        delta: &str,
        cx: &mut Context<Self>,
    ) {
        let now_ms = self.transcript.now_ms();
        let emitted = self
            .transcript
            .stream_batcher
            .push_delta(thread_id, item_id, delta, now_ms);
        for batch in emitted {
            self.commit_stream_batch(&batch);
        }

        if self.transcript.stream_batcher.has_pending() && !self.transcript.has_stream_flush_task()
        {
            let delay_ms = self
                .transcript
                .stream_batcher
                .remaining_flush_ms(now_ms)
                .unwrap_or(self.transcript.stream_batcher.flush_interval_ms)
                .max(1);
            self.schedule_stream_flush(delay_ms, cx);
        }

        cx.notify();
    }

    fn schedule_stream_flush(&mut self, delay_ms: u64, cx: &mut Context<Self>) {
        let wait = Duration::from_millis(delay_ms);
        let task = cx.spawn(async move |weak, cx| {
            cx.background_executor().timer(wait).await;
            let _ = weak.update(cx, |this, cx| {
                this.flush_pending_stream_deltas(false, cx);
            });
        });
        self.transcript.set_stream_flush_task(Some(task));
    }

    pub fn flush_pending_stream_deltas(&mut self, force: bool, cx: &mut Context<Self>) {
        self.transcript.set_stream_flush_task(None);
        let now_ms = self.transcript.now_ms();
        let flushed = if force {
            self.transcript.stream_batcher.flush_now()
        } else {
            self.transcript.stream_batcher.poll_flush(now_ms)
        };
        if let Some(batch) = flushed {
            self.commit_stream_batch(&batch);
            cx.notify();
        } else if !force
            && let Some(remaining_ms) = self.transcript.stream_batcher.remaining_flush_ms(now_ms)
        {
            // R-004: OS timer woke slightly before `flush_interval_ms` elapsed; re-arm for remainder.
            self.schedule_stream_flush(remaining_ms.max(1), cx);
        }
    }

    pub fn finish_stream_item(&mut self, thread_id: &str, item_id: &str, cx: &mut Context<Self>) {
        self.flush_pending_stream_deltas(true, cx);
        if let Some(thread) = self.store.threads.iter_mut().find(|t| t.id == thread_id)
            && let Some(item) = thread.transcript.iter_mut().rev().find(|it| it.id() == item_id)
        {
            item.finish_streaming();
            cx.notify();
        }
    }

    fn commit_stream_batch(&mut self, batch: &StreamBatchFlush) {
        if let Some(result) = self.store.apply_stream_batch(batch)
            && self.store.active_thread_id.as_deref() == Some(batch.thread_id.as_str())
        {
            self.transcript.apply_tail_stream_update(result);
        }
    }

    pub fn toggle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.theme_mode = self.theme_mode.toggle();
        apply_theme_mode(self.theme_mode, cx);
        window.refresh();
        cx.notify();
    }

    pub fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.layout.toggle_sidebar();
        cx.notify();
    }

    pub fn toggle_right_panel(&mut self, window: &Window, cx: &mut Context<Self>) {
        let vw = f32::from(window.viewport_size().width);
        self.layout.toggle_right_panel(vw);
        cx.notify();
    }

    pub fn close_right_panel(&mut self, cx: &mut Context<Self>) {
        self.layout.close_right_panel();
        cx.notify();
    }

    pub fn reset_right_panel_width(&mut self, window: &Window, cx: &mut Context<Self>) {
        let vw = f32::from(window.viewport_size().width);
        self.layout
            .set_right_panel_width(RIGHT_PANEL_DEFAULT_WIDTH, vw);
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
        cx.notify();
    }

    pub fn clear_sidebar_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.store.set_search_query("");
        self.search_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        cx.notify();
    }

    pub fn clear_sidebar_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.store.clear_filters();
        self.search_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        cx.notify();
    }

    pub fn start_new_thread(
        &mut self,
        workspace_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.store.start_new_thread(workspace_id.as_deref());
        self.transcript.reset_for_thread(None, None);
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
        let prev_thread_id = self.store.active_thread_id.clone();
        if self
            .store
            .select_thread(&thread_id, focus_interaction_id.as_deref())
        {
            let same_thread = prev_thread_id.as_deref() == Some(thread_id.as_str());
            if same_thread {
                if let (Some(thread), Some(target_id)) = (
                    self.store.active_thread(),
                    self.store.focused_interaction_id.as_deref(),
                ) {
                    self.transcript
                        .focus_interaction_in_active_thread(thread, target_id);
                }
            } else {
                self.transcript.reset_for_thread(
                    self.store.active_thread(),
                    self.store.focused_interaction_id.as_deref(),
                );
            }
            self.sync_composer_from_store_draft(window, cx);
            cx.notify();
        }
    }

    pub fn select_workspace(&mut self, workspace_id: String, cx: &mut Context<Self>) {
        if self.store.select_workspace(&workspace_id) {
            cx.notify();
        }
    }

    pub fn submit_local_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.workspace_path_input.read(cx).value().to_string();
        if self.store.open_local_workspace(&raw).is_some() {
            self.workspace_path_input
                .update(cx, |input, cx| input.set_value("", window, cx));
            cx.notify();
        }
    }

    pub fn submit_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.composer_textarea.read(cx).value().to_string();
        let prev_thread_id = self.store.active_thread_id.clone();
        if self.store.submit_message(&raw).is_some() {
            let created_or_switched = prev_thread_id != self.store.active_thread_id;
            if created_or_switched {
                self.transcript
                    .reset_for_thread(self.store.active_thread(), None);
            } else if let Some(thread) = self.store.active_thread()
                && let Some(last_idx) = thread.transcript.len().checked_sub(1)
            {
                self.transcript.on_user_message_appended(last_idx);
            }
            self.layout.set_sidebar_nav(self.store.nav_tab);
            self.composer_textarea
                .update(cx, |textarea, cx| textarea.set_value("", window, cx));
            cx.notify();
        }
    }

    pub fn on_transcript_scrolled(&mut self, cx: &mut Context<Self>) {
        self.transcript
            .sync_scroll_anchor(self.store.active_thread());
        cx.notify();
    }

    pub fn jump_transcript_to_bottom(&mut self, cx: &mut Context<Self>) {
        self.transcript.jump_to_bottom();
        cx.notify();
    }

    pub fn load_earlier_history(&mut self, cx: &mut Context<Self>) {
        let Some(thread_id) = self.store.active_thread_id.clone() else {
            return;
        };
        let fallback_top = self
            .store
            .active_thread()
            .and_then(|thread| self.transcript.top_anchor_snapshot(thread));
        let prepended = self.store.load_earlier_history(&thread_id);
        if prepended > 0
            && let Some(thread) = self.store.active_thread()
        {
            self.transcript
                .apply_history_prepend(thread, prepended, fallback_top);
            cx.notify();
        }
    }

    pub fn begin_transcript_selection(
        &mut self,
        block_key: SelectionBlockKey,
        byte_ix: usize,
        click_count: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(thread) = self.store.active_thread() {
            window.focus(&self.transcript.focus_handle, cx);
            self.transcript
                .begin_selection(thread, block_key, byte_ix, click_count);
            cx.notify();
        }
    }

    pub fn is_dragging_selection_block(&self, block_key: &SelectionBlockKey) -> bool {
        self.transcript.is_dragging_block(block_key)
    }

    pub fn update_transcript_selection(
        &mut self,
        block_key: &SelectionBlockKey,
        byte_ix: usize,
        cx: &mut Context<Self>,
    ) {
        if let Some(thread) = self.store.active_thread()
            && self
                .transcript
                .update_selection(thread, block_key, byte_ix)
        {
            cx.notify();
        }
    }

    pub fn end_transcript_selection(&mut self, cx: &mut Context<Self>) {
        if self.transcript.end_selection() {
            cx.notify();
        }
    }

    pub fn copy_text_to_clipboard(
        &mut self,
        feedback_key: String,
        text: String,
        cx: &mut Context<Self>,
    ) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.transcript.mark_copied(feedback_key, cx);
        cx.notify();
    }

    pub fn clear_copied_feedback(&mut self, cx: &mut Context<Self>) {
        self.transcript.clear_copied_feedback();
        cx.notify();
    }

    pub fn toggle_tool_call(&mut self, thread_id: String, tool_id: String, cx: &mut Context<Self>) {
        if let Some(row_idx) = self.store.toggle_tool_call(&thread_id, &tool_id) {
            if self.store.active_thread_id.as_deref() == Some(thread_id.as_str()) {
                self.transcript.remeasure_item(row_idx);
            }
            cx.notify();
        }
    }

    pub fn toggle_question_option(
        &mut self,
        thread_id: String,
        interaction_id: String,
        option_id: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(row_idx) =
            self.store
                .toggle_question_option(&thread_id, &interaction_id, &option_id)
        {
            if self.store.active_thread_id.as_deref() == Some(thread_id.as_str()) {
                self.transcript.remeasure_item(row_idx);
            }
            cx.notify();
        }
    }

    pub fn resolve_approval(
        &mut self,
        thread_id: String,
        interaction_id: String,
        approved: bool,
        note: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let row_idx = self
            .store
            .threads
            .iter()
            .find(|t| t.id == thread_id)
            .and_then(|t| t.find_interaction_index(&interaction_id));
        if self
            .store
            .resolve_approval(&thread_id, &interaction_id, approved, note)
        {
            if let Some(idx) = row_idx
                && self.store.active_thread_id.as_deref() == Some(thread_id.as_str())
            {
                self.transcript.remeasure_item(idx);
            }
            cx.notify();
        }
    }

    pub fn submit_question(
        &mut self,
        thread_id: String,
        interaction_id: String,
        cx: &mut Context<Self>,
    ) {
        let Some((row_idx, selected_options, draft_text)) = self
            .store
            .threads
            .iter()
            .find(|t| t.id == thread_id)
            .and_then(|t| {
                t.transcript.iter().enumerate().find_map(|(idx, item)| {
                    if let TranscriptItem::Interaction { card, .. } = item
                        && card.id == interaction_id
                        && let InteractionPayload::Question(detail) = &card.payload
                    {
                        Some((
                            idx,
                            detail.draft_selected.clone(),
                            detail.draft_free_text.clone(),
                        ))
                    } else {
                        None
                    }
                })
            })
        else {
            return;
        };

        let free_text = self
            .question_inputs
            .get(&interaction_id)
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or(draft_text);

        if self
            .store
            .resolve_question(&thread_id, &interaction_id, selected_options, Some(free_text))
        {
            self.question_inputs.remove(&interaction_id);
            if self.store.active_thread_id.as_deref() == Some(thread_id.as_str()) {
                self.transcript.remeasure_item(row_idx);
            }
            cx.notify();
        }
    }

    pub fn cancel_question(
        &mut self,
        thread_id: String,
        interaction_id: String,
        cx: &mut Context<Self>,
    ) {
        let row_idx = self
            .store
            .threads
            .iter()
            .find(|t| t.id == thread_id)
            .and_then(|t| t.find_interaction_index(&interaction_id));
        if self.store.cancel_question(&thread_id, &interaction_id) {
            self.question_inputs.remove(&interaction_id);
            if let Some(idx) = row_idx
                && self.store.active_thread_id.as_deref() == Some(thread_id.as_str())
            {
                self.transcript.remeasure_item(idx);
            }
            cx.notify();
        }
    }

    pub fn toggle_right_panel_diff_file(&mut self, path: String, cx: &mut Context<Self>) {
        if !self.collapsed_diff_files.remove(&path) {
            self.collapsed_diff_files.insert(path);
        }
        cx.notify();
    }

    fn is_any_text_input_focused(&self, window: &Window, cx: &Context<Self>) -> bool {
        self.search_input.read(cx).focus_handle(cx).is_focused(window)
            || self
                .workspace_path_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .composer_textarea
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .question_inputs
                .values()
                .any(|inp| inp.read(cx).focus_handle(cx).is_focused(window))
    }

    fn sync_composer_from_store_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let draft = self
            .store
            .draft_for(self.store.active_thread_id.as_deref())
            .to_string();
        self.composer_textarea
            .update(cx, |textarea, cx| textarea.set_value(draft, window, cx));
    }

    pub fn select_right_tab(
        &mut self,
        tab: RightPanelTab,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.layout.right_panel_tab == tab {
            return;
        }
        let current_pos = self.current_tab_slider_position();
        self.layout.set_right_panel_tab(tab);
        self.tab_anim = Some(TabSlideAnim {
            from: current_pos,
            to: tab.index() as f32,
            started_at: Instant::now(),
        });
        cx.notify();
    }

    fn current_tab_slider_position(&self) -> f32 {
        match &self.tab_anim {
            Some(anim) => {
                let t = (anim.started_at.elapsed().as_secs_f32()
                    / TAB_SLIDE_DURATION.as_secs_f32())
                .clamp(0.0, 1.0);
                // Smooth cubic ease-out matching Oryn's 180ms pill transition
                let eased = 1.0 - (1.0 - t).powi(3);
                anim.from + (anim.to - anim.from) * eased
            }
            None => self.layout.right_panel_tab.index() as f32,
        }
    }

    fn on_shell_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mods = &event.keystroke.modifiers;

        if mods.control && !mods.alt && event.keystroke.key.eq_ignore_ascii_case("k") {
            if !self.layout.sidebar_open {
                self.layout.sidebar_open = true;
            }
            self.store.set_nav_tab(SidebarNavTab::Threads);
            self.layout.set_sidebar_nav(SidebarNavTab::Threads);
            self.search_input
                .update(cx, |input, cx| input.focus(window, cx));
            cx.notify();
            return;
        }

        // Ctrl+C copies active transcript segment/code-block selection ONLY when no input has focus.
        if mods.control
            && !mods.alt
            && !mods.shift
            && event.keystroke.key.eq_ignore_ascii_case("c")
            && !self.is_any_text_input_focused(window, cx)
            && let Some(selected) = self
                .store
                .active_thread()
                .and_then(|thread| self.transcript.selected_text(thread))
                .map(str::to_string)
        {
            cx.write_to_clipboard(ClipboardItem::new_string(selected));
            cx.stop_propagation();
            return;
        }

        if event.keystroke.key.eq_ignore_ascii_case("escape")
            && !self.is_any_text_input_focused(window, cx)
            && self.transcript.clear_selection()
        {
            cx.notify();
        }
    }

    fn on_resizer_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.click_count >= 2 {
            self.reset_right_panel_width(window, cx);
            return;
        }
        self.resizing_right = true;
        cx.notify();
    }

    fn on_shell_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.resizing_right {
            return;
        }
        let vw = f32::from(window.viewport_size().width);
        let pointer_x = f32::from(event.position.x);
        // Right sheet sits `OUTER_GAP` inside the right window edge.
        // Clamp against `compute_layout`'s effective maximum right width to prevent retreat dead zones.
        let desired_width = vw - OUTER_GAP - pointer_x;
        self.layout.drag_right_panel_width(desired_width, vw);
        cx.notify();
    }

    fn on_shell_mouse_up(
        &mut self,
        _event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut changed = false;
        if self.resizing_right {
            self.resizing_right = false;
            changed = true;
        }
        if self.transcript.end_selection() {
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }
}

impl Render for WorkbenchShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        let vw = f32::from(viewport.width);
        let vh = f32::from(viewport.height);

        self.layout.sync_viewport_width(vw);
        let metrics = self.layout.metrics(vw, vh);

        // Advance sliding pill animation only while active (zero idle frames)
        let slider_pos = self.current_tab_slider_position();
        if let Some(anim) = &self.tab_anim {
            if anim.started_at.elapsed() >= TAB_SLIDE_DURATION {
                self.tab_anim = None;
            } else {
                let entity_id = cx.entity_id();
                window.on_next_frame(move |_, cx| cx.notify(entity_id));
            }
        }

        let theme = cx.global::<GpuiTheme>().clone();
        let chrome_mode = self.layout.chrome_mode;
        let resizing = self.resizing_right;
        let can_send = !self.composer_textarea.read(cx).value().trim().is_empty();
        let store_snapshot = self.store.clone();
        let search_input = self.search_input.clone();
        let workspace_path_input = self.workspace_path_input.clone();
        let composer_textarea = self.composer_textarea.clone();
        let list_state = self.transcript.list_state.clone();
        let transcript_focus = self.transcript.focus_handle.clone();
        let show_jump_to_bottom = self.transcript.show_jump_to_bottom();
        let (show_load_earlier, archived_pages_remaining) = self
            .store
            .active_thread()
            .map(|thread| {
                (
                    self.transcript.show_load_earlier_banner(thread),
                    thread.archived_history_page_count(),
                )
            })
            .unwrap_or((false, 0));
        let weak_shell = cx.weak_entity();
        let right_panel_shell = weak_shell.clone();
        let collapsed_diff_files = self.collapsed_diff_files.clone();

        div()
            .id("workbench-shell-root")
            .size_full()
            .p(px(metrics.outer_gap))
            .bg(theme.bg)
            .text_color(theme.text)
            .font(theme.fonts.ui_font.clone())
            .flex()
            .flex_row()
            .overflow_hidden()
            .when(resizing, |el| el.cursor(CursorStyle::ResizeLeftRight))
            .on_key_down(cx.listener(Self::on_shell_key_down))
            .on_mouse_move(cx.listener(Self::on_shell_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_shell_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_shell_mouse_up))
            // Left sidebar sheet + 8 DIP gap
            .when(metrics.sidebar_visible, |root| {
                root.child(render_sidebar(
                    &theme,
                    SidebarRenderProps {
                        width: metrics.sidebar_width,
                        chrome_mode,
                        store: &store_snapshot,
                        search_input: &search_input,
                        workspace_path_input: &workspace_path_input,
                    },
                    window,
                    cx,
                ))
                .child(div().w(px(metrics.outer_gap)).h_full().flex_shrink_0())
            })
            // Center conversation paper sheet (empty state or virtualized active thread)
            .child(render_thread_sheet(
                &theme,
                ThreadSheetProps {
                    metrics: &metrics,
                    chrome_mode,
                    store: &store_snapshot,
                    composer: &composer_textarea,
                    can_send,
                    viewport_width: vw,
                    viewport_height: vh,
                    list_state,
                    transcript_focus,
                    show_jump_to_bottom,
                    show_load_earlier,
                    archived_pages_remaining,
                    shell: weak_shell,
                },
                window,
                cx,
            ))
            // Interactive 8 DIP left-edge drag resizer + Right paper sheet
            .when(metrics.right_panel_visible, |root| {
                let handle_color = if resizing {
                    theme.brand
                } else {
                    theme.line_strong.opacity(0.0)
                };
                let hover_bar = theme.brand.opacity(0.75);
                root.child(
                    div()
                        .id("right-panel-resizer")
                        .w(px(metrics.outer_gap))
                        .h_full()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(metrics.right_panel_resizable, |el| {
                            el.cursor(CursorStyle::ResizeLeftRight)
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(Self::on_resizer_mouse_down),
                                )
                                .group("resizer")
                        })
                        .child(
                            div()
                                .w(px(3.))
                                .h(px(48.))
                                .rounded_full()
                                .bg(handle_color)
                                .group_hover("resizer", move |s| s.bg(hover_bar)),
                        ),
                )
                .child(render_right_panel(
                    &theme,
                    RightPanelRenderProps {
                        metrics: &metrics,
                        chrome_mode,
                        active_tab: self.layout.right_panel_tab,
                        slider_position: slider_pos,
                        viewport_width: vw,
                        viewport_height: vh,
                        store: &store_snapshot,
                        collapsed_diff_files: &collapsed_diff_files,
                        shell: right_panel_shell,
                    },
                    window,
                    cx,
                ))
            })
    }
}
