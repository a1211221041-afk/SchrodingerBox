use std::time::Duration;

use gpui::{AppContext as _, ClipboardItem, Context, Window};
use gpui_component::input::{InputEvent, InputState, TextareaState};
use workbench_core::command::UiCommand;
use workbench_core::model::{
    DEFAULT_TRANSCRIPT_PAGE_SIZE, InteractionPayload, PayloadSliceRange, SelectionBlockKey,
    StreamBatchFlush, TranscriptItem,
};

use super::WorkbenchShell;

const INITIAL_PAYLOAD_CHUNK_BYTES: usize = 32 * 1024;

impl WorkbenchShell {
    pub(super) fn ensure_question_inputs_for_active_thread(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(thread) = self.store.active_thread() else {
            return;
        };
        let thread_id = thread.id.clone();
        let pending_questions: Vec<(String, String, String, bool)> = thread
            .transcript
            .iter()
            .filter_map(|item| {
                if let TranscriptItem::Interaction { card, .. } = item
                    && card.is_pending()
                    && !self.question_inputs.contains_key(&card.id)
                    && !self.question_textareas.contains_key(&card.id)
                    && let InteractionPayload::Question(detail) = &card.payload
                    && detail.allow_free_text
                {
                    let placeholder = detail
                        .free_text_placeholder
                        .clone()
                        .unwrap_or_else(|| "输入补充说明（可选）…".into());
                    Some((
                        card.id.clone(),
                        placeholder,
                        detail.draft_free_text.clone(),
                        detail.multiline,
                    ))
                } else {
                    None
                }
            })
            .collect();

        for (interaction_id, placeholder, initial_text, multiline) in pending_questions {
            let tid = thread_id.clone();
            let iid = interaction_id.clone();
            if multiline {
                let textarea_entity = cx.new(|cx| {
                    let mut state = TextareaState::new(window, cx)
                        .placeholder(placeholder)
                        .auto_grow(3, 8)
                        .submit_on_enter(false);
                    if !initial_text.is_empty() {
                        state.set_value(initial_text, window, cx);
                    }
                    state
                });
                self._subscriptions.push(cx.subscribe_in(
                    &textarea_entity,
                    window,
                    move |this, state, event: &InputEvent, _, cx| {
                        if matches!(event, InputEvent::Change) {
                            let text = state.read(cx).value().to_string();
                            this.store.set_question_free_text(&tid, &iid, text);
                            cx.notify();
                        }
                    },
                ));
                self.question_textareas
                    .insert(interaction_id, textarea_entity);
            } else {
                let input_entity = cx.new(|cx| {
                    let mut state = InputState::new(window, cx)
                        .placeholder(placeholder)
                        .clean_on_escape();
                    if !initial_text.is_empty() {
                        state.set_value(initial_text, window, cx);
                    }
                    state
                });
                self._subscriptions.push(cx.subscribe_in(
                    &input_entity,
                    window,
                    move |this, state, event: &InputEvent, _, cx| match event {
                        InputEvent::Change => {
                            let text = state.read(cx).value().to_string();
                            this.store.set_question_free_text(&tid, &iid, text);
                            cx.notify();
                        }
                        InputEvent::PressEnter { .. } if !state.read(cx).is_composing() => {
                            this.submit_question(tid.clone(), iid.clone(), cx);
                        }
                        _ => {}
                    },
                ));
                self.question_inputs.insert(interaction_id, input_entity);
            }
        }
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

    pub fn on_transcript_scrolled(&mut self, cx: &mut Context<Self>) {
        self.transcript
            .sync_scroll_anchor(self.store.active_display_thread());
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

        if self.core_handle.is_some() {
            let Some(before_seq) = self
                .store
                .active_thread()
                .and_then(|thread| thread.earliest_loaded_seq)
            else {
                return;
            };
            self.pending_history_anchor = Some((thread_id.clone(), fallback_top));
            self.dispatch_core_command(UiCommand::LoadOlderTranscriptPage {
                thread_id,
                before_seq,
                limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
            });
            cx.notify();
            return;
        }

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
        if let Some(thread) = self.store.active_display_thread() {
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
        if let Some(thread) = self.store.active_display_thread()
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
            let expanded = self
                .store
                .threads
                .iter()
                .find(|t| t.id == thread_id)
                .and_then(|t| t.transcript.get(row_idx))
                .is_some_and(|item| matches!(item, TranscriptItem::ToolCall(rec) if rec.expanded));
            if expanded
                && self.core_handle.is_some()
                && self.store.has_unloaded_payload_blob(&tool_id)
            {
                self.dispatch_core_command(UiCommand::LoadPayloadChunk {
                    thread_id: thread_id.clone(),
                    item_id: tool_id,
                    range: PayloadSliceRange::Bytes {
                        offset: 0,
                        limit: INITIAL_PAYLOAD_CHUNK_BYTES,
                    },
                });
            }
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
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::ResolveApproval {
                thread_id,
                interaction_id,
                approved,
                note,
            });
            cx.notify();
            return;
        }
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
            .question_textareas
            .get(&interaction_id)
            .map(|ta| ta.read(cx).value().to_string())
            .or_else(|| {
                self.question_inputs
                    .get(&interaction_id)
                    .map(|input| input.read(cx).value().to_string())
            })
            .unwrap_or(draft_text);

        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::ResolveQuestion {
                thread_id,
                interaction_id,
                selected_options,
                free_text: Some(free_text),
            });
            cx.notify();
            return;
        }

        if self
            .store
            .resolve_question(&thread_id, &interaction_id, selected_options, Some(free_text))
        {
            self.question_inputs.remove(&interaction_id);
            self.question_textareas.remove(&interaction_id);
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
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::CancelQuestion {
                thread_id,
                interaction_id,
            });
            cx.notify();
            return;
        }
        let row_idx = self
            .store
            .threads
            .iter()
            .find(|t| t.id == thread_id)
            .and_then(|t| t.find_interaction_index(&interaction_id));
        if self.store.cancel_question(&thread_id, &interaction_id) {
            self.question_inputs.remove(&interaction_id);
            self.question_textareas.remove(&interaction_id);
            if let Some(idx) = row_idx
                && self.store.active_thread_id.as_deref() == Some(thread_id.as_str())
            {
                self.transcript.remeasure_item(idx);
            }
            cx.notify();
        }
    }
}
