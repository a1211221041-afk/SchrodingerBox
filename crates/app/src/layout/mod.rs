//! Three-column adaptive workbench shell hosting sidebar, center thread sheet
//! (virtualized transcript + reading anchor + selection/copy), interactive right-panel
//! left-edge resizer, floating composer with IME guard & model/thinking pickers,
//! real Windows process memory telemetry, and M0 60 token/s streaming benchmark runner.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::{
    AppContext as _, ClipboardItem, Context, CursorStyle, Entity, Focusable as _,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, Render, Styled, Subscription, Task, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::input::{InputEvent, InputState, TextareaState};
use workbench_core::layout::{
    LayoutState, OUTER_GAP, RIGHT_PANEL_DEFAULT_WIDTH, RightPanelTab,
};
use workbench_core::model::{
    ComposerEnterAction, InteractionPayload, SelectionBlockKey, SidebarNavTab, StreamBatchFlush,
    ThinkingLevel, TranscriptItem, TranscriptSelection, WorkbenchStore,
    decide_composer_enter_action,
};
use workbench_core::process::{ProcessMemorySample, sample_current_process_memory};
use workbench_core::replay::{ReplayBenchStats, ReplayScenario, StreamReplayGenerator};
use workbench_core::theme::ThemeMode;

use crate::AutomationConfig;
use crate::composer::ComposerPopupMenu;
use crate::right_panel::{RightPanelRenderProps, render_right_panel};
use crate::sidebar::{SidebarRenderProps, render_sidebar};
use crate::theme::{GpuiTheme, apply_theme_mode};
use crate::thread::{ThreadSheetProps, TranscriptController, render_thread_sheet};
use crate::window::LaunchConfig;

const TAB_SLIDE_DURATION: Duration = Duration::from_millis(180);
const MEMORY_POLL_INTERVAL: Duration = Duration::from_secs(5);

struct TabSlideAnim {
    from: f32,
    to: f32,
    started_at: Instant,
}

struct ActiveReplayBench {
    recording: bool,
    stats: ReplayBenchStats,
    last_render_at: Option<Instant>,
    pending_delta_enqueued_at: Option<Instant>,
    awaiting_paint_for_commit: Option<Instant>,
    peak_private_ws_bytes: Option<u64>,
}

impl ActiveReplayBench {
    fn new(target_tps: u32) -> Self {
        Self {
            recording: false,
            stats: ReplayBenchStats::new(target_tps),
            last_render_at: None,
            pending_delta_enqueued_at: None,
            awaiting_paint_for_commit: None,
            peak_private_ws_bytes: None,
        }
    }

    fn update_peak_memory(&mut self, sample: &ProcessMemorySample) {
        self.peak_private_ws_bytes = Some(
            self.peak_private_ws_bytes
                .map_or(sample.private_working_set_bytes, |prev| {
                    prev.max(sample.private_working_set_bytes)
                }),
        );
    }
}

pub struct WorkbenchShell {
    theme_mode: ThemeMode,
    layout: LayoutState,
    store: WorkbenchStore,
    transcript: TranscriptController,
    search_input: Entity<InputState>,
    workspace_path_input: Entity<InputState>,
    composer_textarea: Entity<TextareaState>,
    composer_menu: Option<ComposerPopupMenu>,
    question_inputs: BTreeMap<String, Entity<InputState>>,
    collapsed_diff_files: BTreeSet<String>,
    resizing_right: bool,
    tab_anim: Option<TabSlideAnim>,
    replay_stream_task: Option<Task<()>>,
    _memory_poll_task: Option<Task<()>>,
    bench_state: Option<ActiveReplayBench>,
    _subscriptions: Vec<Subscription>,
}

impl WorkbenchShell {
    pub fn new(
        config: &LaunchConfig,
        automation: &AutomationConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut layout = LayoutState::new(config.chrome_mode);
        layout.sidebar_open = !config.sidebar_collapsed;
        layout.right_panel_override = config
            .right_panel_override
            .or_else(|| automation.scenario.default_right_panel_override());
        layout.right_panel_tab = config.initial_tab;

        let mut store = automation.scenario.build_store();
        // Sample real Windows Private Working Set on startup (zero subprocesses).
        if let Ok(sample) = sample_current_process_memory() {
            store
                .memory_readings
                .update_app_private_ws_kib(sample.private_working_set_kib());
        }

        let initial_thread_id = store.active_thread_id.clone();
        let initial_count = store.active_thread().map_or(0, |t| t.transcript.len());
        let mut transcript =
            TranscriptController::new(initial_thread_id, initial_count, cx.weak_entity(), cx);
        if let (Some(thread), Some(target_id)) = (
            store.active_thread(),
            store.focused_interaction_id.as_deref(),
        ) {
            transcript.focus_interaction_in_active_thread(thread, target_id);
        }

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
                |this, state, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => cx.notify(),
                    InputEvent::PressEnter { .. } if !state.read(cx).is_composing() => {
                        this.submit_local_workspace(window, cx);
                    }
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
                    InputEvent::PressEnter { shift, .. } => {
                        let snapshot = state.read(cx);
                        let action = decide_composer_enter_action(
                            snapshot.is_composing(),
                            *shift,
                            !snapshot.value().trim().is_empty(),
                        );
                        if action == ComposerEnterAction::Submit {
                            this.submit_composer(window, cx);
                        }
                    }
                    InputEvent::Focus | InputEvent::Blur => cx.notify(),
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
                            InputEvent::PressEnter { .. } if !state.read(cx).is_composing() => {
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

        let is_one_shot_automation =
            automation.sample_memory_out.is_some() || automation.replay_bench_out.is_some();

        let memory_poll_task = if is_one_shot_automation {
            None
        } else {
            Some(cx.spawn(async move |weak, cx| {
                loop {
                    cx.background_executor().timer(MEMORY_POLL_INTERVAL).await;
                    let alive = weak.update(cx, |this, cx| {
                        this.refresh_memory_sample_if_changed(cx);
                    });
                    if alive.is_err() {
                        return;
                    }
                }
            }))
        };

        let mut shell = Self {
            theme_mode: config.theme,
            layout,
            store,
            transcript,
            search_input,
            workspace_path_input,
            composer_textarea,
            composer_menu: None,
            question_inputs,
            collapsed_diff_files: BTreeSet::new(),
            resizing_right: false,
            tab_anim: None,
            replay_stream_task: None,
            _memory_poll_task: memory_poll_task,
            bench_state: None,
            _subscriptions: subscriptions,
        };

        if let Some(out_path) = automation.replay_bench_out.clone() {
            shell.spawn_automated_replay_bench(
                automation.scenario,
                automation.bench_tokens,
                automation.bench_tokens_per_sec,
                automation.settle_ms,
                out_path,
                cx,
            );
        } else if let Some(out_path) = automation.sample_memory_out.clone() {
            shell.spawn_automated_memory_sample(
                automation.scenario,
                automation.settle_ms,
                out_path,
                cx,
            );
        } else if automation.replay_stream {
            shell.spawn_interactive_replay_stream(
                automation.bench_tokens_per_sec,
                automation.bench_tokens,
                cx,
            );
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

    pub fn refresh_memory_sample(&mut self, cx: &mut Context<Self>) {
        if let Ok(sample) = sample_current_process_memory() {
            self.store
                .memory_readings
                .update_app_private_ws_kib(sample.private_working_set_kib());
            cx.notify();
        }
    }

    fn refresh_memory_sample_if_changed(&mut self, cx: &mut Context<Self>) {
        if let Ok(sample) = sample_current_process_memory() {
            let kib = sample.private_working_set_kib();
            if self.store.memory_readings.app_private_ws_kib != Some(kib) {
                self.store.memory_readings.update_app_private_ws_kib(kib);
                cx.notify();
            }
        }
    }

    fn spawn_automated_memory_sample(
        &mut self,
        scenario: ReplayScenario,
        settle_ms: u64,
        out_path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        self.replay_stream_task = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(settle_ms))
                .await;
            let _ = weak.update(cx, |this, cx| {
                let sample = sample_current_process_memory()
                    .expect("failed to sample Windows private working set");
                this.store
                    .memory_readings
                    .update_app_private_ws_kib(sample.private_working_set_kib());
                let json = format!(
                    concat!(
                        "{{\n",
                        "  \"scenario\": \"{}\",\n",
                        "  \"settle_ms\": {},\n",
                        "  \"active_harness_processes\": {},\n",
                        "  \"thread_count\": {},\n",
                        "  \"is_empty_state\": {},\n",
                        "  \"memory\": {}\n",
                        "}}\n"
                    ),
                    scenario.as_str(),
                    settle_ms,
                    this.store.memory_readings.active_harness_processes,
                    this.store.threads.len(),
                    this.store.is_empty_state(),
                    indent_json_block(&sample.to_json_object(), 2),
                );
                write_json_report(&out_path, &json);
                cx.quit();
            });
        }));
    }

    fn spawn_automated_replay_bench(
        &mut self,
        scenario: ReplayScenario,
        total_tokens: usize,
        tokens_per_sec: u32,
        settle_ms: u64,
        out_path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        let Some(thread_id) = self.store.active_thread_id.clone() else {
            return;
        };
        let chunks = StreamReplayGenerator::new(tokens_per_sec, total_tokens).generate();
        let item_id = format!("{thread_id}-bench-60tps");
        self.bench_state = Some(ActiveReplayBench::new(tokens_per_sec));

        self.replay_stream_task = Some(cx.spawn(async move |weak, cx| {
            // Allow initial GPUI swapchain + DirectWrite layout to warm up.
            cx.background_executor()
                .timer(Duration::from_millis(400))
                .await;

            let memory_before = sample_current_process_memory().ok();
            let started_at = Instant::now();
            let started_ok = weak.update(cx, |this, cx| {
                if let Some(bench) = this.bench_state.as_mut() {
                    bench.recording = true;
                    bench.last_render_at = Some(Instant::now());
                    if let Some(ref sample) = memory_before {
                        bench.update_peak_memory(sample);
                    }
                }
                cx.notify();
            });
            if started_ok.is_err() {
                return;
            }

            for chunk in chunks {
                let target_elapsed = Duration::from_millis(chunk.due_ms);
                let elapsed = started_at.elapsed();
                if target_elapsed > elapsed {
                    cx.background_executor()
                        .timer(target_elapsed - elapsed)
                        .await;
                }
                let seq = chunk.seq;
                let updated = weak.update(cx, |this, cx| {
                    if let Some(bench) = this.bench_state.as_mut() {
                        bench.stats.record_token(chunk.delta.len());
                        if bench.pending_delta_enqueued_at.is_none() {
                            bench.pending_delta_enqueued_at = Some(Instant::now());
                        }
                        if seq.is_multiple_of(30)
                            && let Ok(sample) = sample_current_process_memory()
                        {
                            bench.update_peak_memory(&sample);
                            this.store
                                .memory_readings
                                .update_app_private_ws_kib(sample.private_working_set_kib());
                        }
                    }
                    this.enqueue_stream_delta(&thread_id, &item_id, &chunk.delta, cx);
                });
                if updated.is_err() {
                    return;
                }
            }

            let stream_duration_ms = started_at.elapsed().as_secs_f64() * 1000.0;
            let _ = weak.update(cx, |this, cx| {
                this.finish_stream_item(&thread_id, &item_id, cx);
                if let Some(bench) = this.bench_state.as_mut() {
                    bench.stats.finish(stream_duration_ms);
                    if let Ok(sample) = sample_current_process_memory() {
                        bench.update_peak_memory(&sample);
                    }
                }
            });

            // Wait for final painted frame + post-stream settle before sampling after-memory.
            cx.background_executor()
                .timer(Duration::from_millis(settle_ms.max(250)))
                .await;

            let _ = weak.update(cx, |this, cx| {
                let memory_after = sample_current_process_memory().ok();
                if let Some(ref sample) = memory_after {
                    this.store
                        .memory_readings
                        .update_app_private_ws_kib(sample.private_working_set_kib());
                }
                if let Some(mut bench) = this.bench_state.take() {
                    bench.recording = false;
                    if let Some(ref sample) = memory_after {
                        bench.update_peak_memory(sample);
                    }
                    let json = bench.stats.to_json_report(
                        scenario,
                        memory_before.as_ref(),
                        bench.peak_private_ws_bytes,
                        memory_after.as_ref(),
                    );
                    write_json_report(&out_path, &json);
                }
                cx.quit();
            });
        }));
    }

    fn spawn_interactive_replay_stream(
        &mut self,
        tokens_per_sec: u32,
        total_tokens: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(thread_id) = self.store.active_thread_id.clone() else {
            return;
        };
        let chunks = StreamReplayGenerator::new(tokens_per_sec, total_tokens).generate();
        let item_id = format!("{thread_id}-replay-stream");
        let started_at = Instant::now();
        self.replay_stream_task = Some(cx.spawn(async move |weak, cx| {
            let mut last_tick_sec = 0u64;
            for chunk in chunks {
                let target_elapsed = Duration::from_millis(chunk.due_ms);
                let elapsed = started_at.elapsed();
                if target_elapsed > elapsed {
                    cx.background_executor()
                        .timer(target_elapsed - elapsed)
                        .await;
                }
                let now_sec = started_at.elapsed().as_secs();
                let delta_sec = now_sec.saturating_sub(last_tick_sec);
                last_tick_sec = now_sec;
                let updated = weak.update(cx, |this, cx| {
                    if delta_sec > 0 {
                        this.store.tick_active_turn_elapsed(delta_sec);
                    }
                    this.enqueue_stream_delta(&thread_id, &item_id, &chunk.delta, cx);
                });
                if updated.is_err() {
                    return;
                }
            }
            let _ = weak.update(cx, |this, cx| {
                this.finish_stream_item(&thread_id, &item_id, cx);
                this.replay_stream_task = None;
            });
        }));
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
            if let Some(bench) = self.bench_state.as_mut()
                && bench.recording
            {
                bench.stats.record_batch_commit();
                if let Some(enqueued_at) = bench.pending_delta_enqueued_at.take()
                    && bench.awaiting_paint_for_commit.is_none()
                {
                    bench.awaiting_paint_for_commit = Some(enqueued_at);
                }
            }
        }
    }

    pub fn toggle_composer_menu(&mut self, menu: ComposerPopupMenu, cx: &mut Context<Self>) {
        self.composer_menu = if self.composer_menu == Some(menu) {
            None
        } else {
            Some(menu)
        };
        cx.notify();
    }

    pub fn select_model(&mut self, model_id: String, cx: &mut Context<Self>) {
        self.store.select_model(&model_id);
        self.composer_menu = None;
        cx.notify();
    }

    pub fn set_thinking_level(&mut self, level: ThinkingLevel, cx: &mut Context<Self>) {
        self.store.set_thinking_level(level);
        self.composer_menu = None;
        cx.notify();
    }

    pub fn stop_active_turn(&mut self, cx: &mut Context<Self>) {
        self.composer_menu = None;
        // Cancel any active local replay stream before settling the turn in the store.
        self.replay_stream_task = None;
        self.flush_pending_stream_deltas(true, cx);
        if let Some(outcome) = self.store.stop_active_turn() {
            self.transcript
                .on_turn_stopped(outcome.notice_index, &outcome.interrupted_tool_indices);
            cx.notify();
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
        self.composer_menu = None;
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
        self.composer_menu = None;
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
        // State-layer IME protection: never submit while an active IME marked range is composing.
        let snapshot = self.composer_textarea.read(cx);
        if snapshot.is_composing() {
            return;
        }
        let raw = snapshot.value().to_string();
        self.composer_menu = None;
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
            self.composer_menu = None;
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

        if event.keystroke.key.eq_ignore_ascii_case("escape") {
            if self.composer_menu.take().is_some() {
                cx.notify();
                return;
            }
            if !self.is_any_text_input_focused(window, cx) && self.transcript.clear_selection() {
                cx.notify();
            }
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

        // Record real GPUI render cadence and delta-to-paint latency when automated bench is active.
        if let Some(bench) = self.bench_state.as_mut()
            && bench.recording
        {
            let now = Instant::now();
            if let Some(prev) = bench.last_render_at {
                bench
                    .stats
                    .record_frame_ms(now.duration_since(prev).as_secs_f64() * 1000.0);
            }
            bench.last_render_at = Some(now);
            if let Some(enqueued_at) = bench.awaiting_paint_for_commit.take() {
                let weak = cx.weak_entity();
                window.on_next_frame(move |_, cx| {
                    let latency_ms = enqueued_at.elapsed().as_secs_f64() * 1000.0;
                    let _ = weak.update(cx, |this, _| {
                        if let Some(b) = this.bench_state.as_mut() {
                            b.stats.record_delta_to_paint_ms(latency_ms);
                        }
                    });
                });
            }
        }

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
        let composer_snapshot = self.composer_textarea.read(cx);
        let can_send = !composer_snapshot.value().trim().is_empty();
        let is_composing = composer_snapshot.is_composing();
        let open_composer_menu = self.composer_menu;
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
                    is_composing,
                    open_composer_menu,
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

fn indent_json_block(json: &str, spaces: usize) -> String {
    let prefix = " ".repeat(spaces);
    let mut lines = json.lines();
    let Some(first) = lines.next() else {
        return String::new();
    };
    let mut out = String::from(first);
    for line in lines {
        out.push('\n');
        out.push_str(&prefix);
        out.push_str(line);
    }
    out
}

fn write_json_report(path: &PathBuf, json: &str) {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(path, json).expect("failed to write JSON telemetry report");
}
