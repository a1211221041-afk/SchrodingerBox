use std::time::Duration;

use gpui::{AppContext as _, ClipboardItem, Context, Entity, Pixels, Point, Window, point, px};
use gpui_base::TextSelection;
use gpui_component::input::{InputEvent, InputState, TextareaState};
use gpui_component::text::TextViewState;
use workbench_core::command::UiCommand;
use workbench_core::model::{
    DEFAULT_TRANSCRIPT_PAGE_SIZE, DraftAnnotation, HarnessKind, InteractionPayload,
    InteractionResolution, PayloadSliceRange, QuestionPromptAnswer, StreamBatchFlush,
    StreamDeltaBatcher, ThreadRunState, TranscriptItem, WorkbenchStore, find_highlight_spans,
    is_system_watch_wake_message, parse_file_preview_annotation_target, split_search_terms,
};
use workbench_core::peer::{RemoteInteractionAction, RemoteThreadViewUpdate};

pub(crate) fn resolve_transcript_tool_item_index(
    store: &WorkbenchStore,
    tool_item_id: &str,
) -> Option<usize> {
    if tool_item_id.trim().is_empty() {
        return None;
    }
    store
        .active_display_thread()
        .and_then(|thread| thread.find_transcript_item_index(tool_item_id))
}

use crate::thread::annotations::{
    AnnotatableSelection, BtwQueueItem, PendingAnnotationPopover,
    partition_quotes_and_noted_annotations, resolve_numbered_assistant_annotations,
};

use super::{WorkbenchShell, question_input_key};

const INITIAL_PAYLOAD_CHUNK_BYTES: usize = crate::cards::OUTPUT_PAGE_BYTES;
const ANCHOR_JUMP_HIGHLIGHT_DURATION: Duration = Duration::from_millis(160);

/// 60 Hz frame-paced flush interval for remote streaming deltas (`WO-119B`).
pub(super) const REMOTE_STREAM_FLUSH_INTERVAL_MS: u64 = 16;
/// Early-flush byte threshold for the remote UI delta batcher (`WO-119B`).
pub(super) const REMOTE_STREAM_MAX_BUFFERED_BYTES: usize = 4 * 1024;

/// Streaming delta channel tracked by [`RemoteStreamBatchState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RemoteStreamDeltaKind {
    AssistantText,
    ReasoningSummary,
    ReasoningDetail,
    ToolOutput,
}

/// Coalesced remote streaming delta ready to commit to `WorkbenchStore` and `TextViewState`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RemoteStreamBatchFlush {
    pub host_id: String,
    pub thread_id: String,
    pub item_id: String,
    pub kind: RemoteStreamDeltaKind,
    pub delta: String,
    #[cfg_attr(not(test), allow(dead_code))]
    pub merged_chunks: usize,
}

impl RemoteStreamBatchFlush {
    pub(super) fn to_view_update(&self) -> RemoteThreadViewUpdate {
        match self.kind {
            RemoteStreamDeltaKind::AssistantText => RemoteThreadViewUpdate::StreamTextDelta {
                item_id: self.item_id.clone(),
                delta: self.delta.clone(),
            },
            RemoteStreamDeltaKind::ReasoningSummary => RemoteThreadViewUpdate::ReasoningDelta {
                item_id: self.item_id.clone(),
                delta: self.delta.clone(),
                is_summary: true,
            },
            RemoteStreamDeltaKind::ReasoningDetail => RemoteThreadViewUpdate::ReasoningDelta {
                item_id: self.item_id.clone(),
                delta: self.delta.clone(),
                is_summary: false,
            },
            RemoteStreamDeltaKind::ToolOutput => RemoteThreadViewUpdate::ToolOutputDelta {
                item_id: self.item_id.clone(),
                delta: self.delta.clone(),
            },
        }
    }
}

/// Independent remote streaming delta batcher bound to a single `(host_id, thread_id)` scope
/// (`WO-119B`). Completely isolated from the local `TranscriptController::stream_batcher`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RemoteStreamBatchState {
    batcher: StreamDeltaBatcher,
    scope: Option<(String, String)>,
    pending_kind: Option<RemoteStreamDeltaKind>,
}

impl Default for RemoteStreamBatchState {
    fn default() -> Self {
        Self {
            batcher: StreamDeltaBatcher::new(
                REMOTE_STREAM_FLUSH_INTERVAL_MS,
                REMOTE_STREAM_MAX_BUFFERED_BYTES,
            ),
            scope: None,
            pending_kind: None,
        }
    }
}

impl RemoteStreamBatchState {
    pub(super) fn bind_scope(
        &mut self,
        host_id: impl Into<String>,
        thread_id: impl Into<String>,
    ) {
        let _ = self.batcher.flush_now();
        self.pending_kind = None;
        self.scope = Some((host_id.into(), thread_id.into()));
    }

    pub(super) fn clear(&mut self) {
        let _ = self.batcher.flush_now();
        self.pending_kind = None;
        self.scope = None;
    }

    pub(super) fn matches_scope(&self, host_id: &str, thread_id: &str) -> bool {
        self.scope
            .as_ref()
            .is_some_and(|(h, t)| h == host_id && t == thread_id)
    }

    pub(super) fn matches_host(&self, host_id: &str) -> bool {
        self.scope.as_ref().is_some_and(|(h, _)| h == host_id)
    }

    pub(super) fn has_pending(&self) -> bool {
        self.batcher.has_pending()
    }

    pub(super) fn flush_interval_ms(&self) -> u64 {
        self.batcher.flush_interval_ms
    }

    pub(super) fn remaining_flush_ms(&self, now_ms: u64) -> Option<u64> {
        self.batcher.remaining_flush_ms(now_ms)
    }

    #[cfg(test)]
    pub(super) fn scope(&self) -> Option<(&str, &str)> {
        self.scope
            .as_ref()
            .map(|(h, t)| (h.as_str(), t.as_str()))
    }

    /// Buffers a remote delta strictly for the currently bound `(host_id, thread_id)` scope.
    /// Packets from any other host/thread (or after `clear()`) are dropped immediately so
    /// late arrivals can never bleed into an identically named thread.
    pub(super) fn push_delta(
        &mut self,
        host_id: &str,
        thread_id: &str,
        item_id: &str,
        kind: RemoteStreamDeltaKind,
        delta: &str,
        now_ms: u64,
    ) -> Vec<RemoteStreamBatchFlush> {
        if delta.is_empty() || !self.matches_scope(host_id, thread_id) {
            return Vec::new();
        }
        let mut emitted = Vec::new();
        if self.batcher.has_pending()
            && self.pending_kind != Some(kind)
            && let Some(prev) = self.flush_now()
        {
            emitted.push(prev);
        }
        let flushes = self.batcher.push_delta(thread_id, item_id, delta, now_ms);
        for flush in flushes {
            emitted.push(RemoteStreamBatchFlush {
                host_id: host_id.to_string(),
                thread_id: flush.thread_id,
                item_id: flush.item_id,
                kind,
                delta: flush.delta,
                merged_chunks: flush.merged_chunks,
            });
        }
        self.pending_kind = self.batcher.has_pending().then_some(kind);
        emitted
    }

    pub(super) fn poll_flush(&mut self, now_ms: u64) -> Option<RemoteStreamBatchFlush> {
        let flush = self.batcher.poll_flush(now_ms)?;
        let kind = self.pending_kind.take()?;
        let (host_id, _) = self.scope.as_ref()?.clone();
        Some(RemoteStreamBatchFlush {
            host_id,
            thread_id: flush.thread_id,
            item_id: flush.item_id,
            kind,
            delta: flush.delta,
            merged_chunks: flush.merged_chunks,
        })
    }

    pub(super) fn flush_now(&mut self) -> Option<RemoteStreamBatchFlush> {
        let flush = self.batcher.flush_now()?;
        let kind = self.pending_kind.take()?;
        let (host_id, _) = self.scope.as_ref()?.clone();
        Some(RemoteStreamBatchFlush {
            host_id,
            thread_id: flush.thread_id,
            item_id: flush.item_id,
            kind,
            delta: flush.delta,
            merged_chunks: flush.merged_chunks,
        })
    }
}

impl WorkbenchShell {
    pub(super) fn ensure_question_inputs_for_active_thread(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(thread) = self.store.active_display_thread() else {
            return;
        };
        let thread_id = thread.id.clone();
        struct PendingQuestionFieldSpec {
            key: String,
            interaction_id: String,
            prompt_index: Option<usize>,
            placeholder: String,
            initial_text: String,
            multiline: bool,
        }
        let mut pending_fields: Vec<PendingQuestionFieldSpec> = Vec::new();
        for item in &thread.transcript {
            let TranscriptItem::Interaction { card, .. } = item else {
                continue;
            };
            if !card.is_pending() {
                continue;
            }
            let InteractionPayload::Question(detail) = &card.payload else {
                continue;
            };
            if detail.has_structured_prompts() {
                for (pi, prompt) in detail.prompts.iter().enumerate() {
                    if !prompt.allow_free_text {
                        continue;
                    }
                    let key = question_input_key(&card.id, Some(pi));
                    if self.question_inputs.contains_key(&key)
                        || self.question_textareas.contains_key(&key)
                    {
                        continue;
                    }
                    pending_fields.push(PendingQuestionFieldSpec {
                        key,
                        interaction_id: card.id.clone(),
                        prompt_index: Some(pi),
                        placeholder: prompt
                            .free_text_placeholder
                            .clone()
                            .unwrap_or_else(|| "输入补充说明（可选）…".into()),
                        initial_text: prompt.draft_free_text.clone(),
                        multiline: prompt.multiline,
                    });
                }
            } else if detail.allow_free_text
                && !self.question_inputs.contains_key(&card.id)
                && !self.question_textareas.contains_key(&card.id)
            {
                pending_fields.push(PendingQuestionFieldSpec {
                    key: card.id.clone(),
                    interaction_id: card.id.clone(),
                    prompt_index: None,
                    placeholder: detail
                        .free_text_placeholder
                        .clone()
                        .unwrap_or_else(|| "输入补充说明（可选）…".into()),
                    initial_text: detail.draft_free_text.clone(),
                    multiline: detail.multiline,
                });
            }
        }

        for spec in pending_fields {
            let tid = thread_id.clone();
            let iid = spec.interaction_id;
            let prompt_index = spec.prompt_index;
            if spec.multiline {
                let textarea_entity = cx.new(|cx| {
                    let mut state = TextareaState::new(window, cx)
                        .placeholder(spec.placeholder)
                        .auto_grow(3, 8)
                        .submit_on_enter(false);
                    if !spec.initial_text.is_empty() {
                        state.set_value(spec.initial_text, window, cx);
                    }
                    state
                });
                self._subscriptions.push(cx.subscribe_in(
                    &textarea_entity,
                    window,
                    move |this, state, event: &InputEvent, _, cx| {
                        if matches!(event, InputEvent::Change) {
                            let text = state.read(cx).value().to_string();
                            if let Some(pi) = prompt_index {
                                this.store
                                    .set_question_prompt_free_text(&tid, &iid, pi, text);
                            } else {
                                this.store.set_question_free_text(&tid, &iid, text);
                            }
                            cx.notify();
                        }
                    },
                ));
                self.question_textareas.insert(spec.key, textarea_entity);
            } else {
                let input_entity = cx.new(|cx| {
                    let mut state = InputState::new(window, cx)
                        .placeholder(spec.placeholder)
                        .clean_on_escape();
                    if !spec.initial_text.is_empty() {
                        state.set_value(spec.initial_text, window, cx);
                    }
                    state
                });
                self._subscriptions.push(cx.subscribe_in(
                    &input_entity,
                    window,
                    move |this, state, event: &InputEvent, _, cx| match event {
                        InputEvent::Change => {
                            let text = state.read(cx).value().to_string();
                            if let Some(pi) = prompt_index {
                                this.store
                                    .set_question_prompt_free_text(&tid, &iid, pi, text);
                            } else {
                                this.store.set_question_free_text(&tid, &iid, text);
                            }
                            cx.notify();
                        }
                        InputEvent::PressEnter { .. } if !state.read(cx).is_composing() => {
                            this.submit_question(tid.clone(), iid.clone(), cx);
                        }
                        _ => {}
                    },
                ));
                self.question_inputs.insert(spec.key, input_entity);
            }
        }
    }

    /// Feeds a high-frequency token delta into `StreamDeltaBatcher` and commits coalesced
    /// batches to the tail assistant message without rebuilding earlier rows or selection state.
    ///
    /// Triggers `cx.notify()` strictly when at least one batch with actual visible content changes
    /// is flushed and committed (`V4-01`), avoiding spurious repaints while deltas are buffering.
    pub fn enqueue_stream_delta(
        &mut self,
        thread_id: &str,
        item_id: &str,
        delta: &str,
        cx: &mut Context<Self>,
    ) {
        if self.enqueue_stream_delta_batched(thread_id, item_id, delta, cx) {
            cx.notify();
        }
    }

    pub(super) fn enqueue_stream_delta_batched(
        &mut self,
        thread_id: &str,
        item_id: &str,
        delta: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let now_ms = self.transcript.now_ms();
        let emitted = self
            .transcript
            .stream_batcher
            .push_delta(thread_id, item_id, delta, now_ms);
        let mut committed_any = false;
        for batch in emitted {
            if self.commit_stream_batch(&batch, cx) {
                committed_any = true;
            }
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

        committed_any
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
            if self.commit_stream_batch(&batch, cx) {
                cx.notify();
            }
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
            && let Some(item) = thread
                .transcript
                .iter_mut()
                .rev()
                .find(|it| it.id() == item_id)
            && matches!(
                item,
                TranscriptItem::AssistantMessage {
                    is_streaming: true,
                    ..
                }
            )
        {
            item.finish_streaming();
            cx.notify();
        }
    }

    fn commit_stream_batch(&mut self, batch: &StreamBatchFlush, cx: &mut Context<Self>) -> bool {
        if let Some(result) = self.store.apply_stream_batch(batch)
            && self.store.active_thread_id.as_deref() == Some(batch.thread_id.as_str())
        {
            // Streaming hot path (`V3-11`): append directly via `TextViewState::push_str`
            // without rebuilding the entity or reparsing earlier blocks.
            self.transcript
                .text_views
                .push_stream_delta(&batch.item_id, &batch.delta, cx);
            // C1: streaming deltas on the same message only mark `tail_changed`,
            // never inflating `new_message_count`.
            self.transcript.record_detached_tail_changed(false);
            self.transcript.apply_tail_stream_update(result);
            if let Some(thread) = self.store.active_display_thread() {
                self.transcript.sync_with_thread(thread);
            }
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
            return true;
        }
        false
    }

    pub(super) fn clear_remote_stream_batch(&mut self) {
        self.remote_stream_flush_task = None;
        self.remote_stream_batcher.clear();
    }

    pub(super) fn bind_remote_stream_scope(&mut self, host_id: &str, thread_id: &str) {
        self.remote_stream_flush_task = None;
        self.remote_stream_batcher.bind_scope(host_id, thread_id);
    }

    pub(super) fn enqueue_remote_stream_delta(
        &mut self,
        host_id: &str,
        thread_id: &str,
        item_id: &str,
        kind: RemoteStreamDeltaKind,
        delta: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let is_active_remote = self
            .store
            .active_remote_thread
            .as_ref()
            .is_some_and(|r| r.host_id == host_id && r.summary.thread_id == thread_id);
        if !is_active_remote {
            return false;
        }
        if !self.remote_stream_batcher.matches_scope(host_id, thread_id) {
            self.bind_remote_stream_scope(host_id, thread_id);
        }

        let now_ms = self.transcript.now_ms();
        let emitted = self
            .remote_stream_batcher
            .push_delta(host_id, thread_id, item_id, kind, delta, now_ms);
        let mut committed_any = false;
        for batch in emitted {
            if self.commit_remote_stream_batch(&batch, cx) {
                committed_any = true;
            }
        }

        if self.remote_stream_batcher.has_pending() && self.remote_stream_flush_task.is_none() {
            let delay_ms = self
                .remote_stream_batcher
                .remaining_flush_ms(now_ms)
                .unwrap_or_else(|| self.remote_stream_batcher.flush_interval_ms())
                .max(1);
            self.schedule_remote_stream_flush(delay_ms, cx);
        }

        committed_any
    }

    fn schedule_remote_stream_flush(&mut self, delay_ms: u64, cx: &mut Context<Self>) {
        let wait = Duration::from_millis(delay_ms);
        let task = cx.spawn(async move |weak, cx| {
            cx.background_executor().timer(wait).await;
            let _ = weak.update(cx, |this, cx| {
                if this.flush_remote_stream_batch(false, cx) {
                    cx.notify();
                }
            });
        });
        self.remote_stream_flush_task = Some(task);
    }

    pub(super) fn flush_remote_stream_batch(&mut self, force: bool, cx: &mut Context<Self>) -> bool {
        self.remote_stream_flush_task = None;
        let now_ms = self.transcript.now_ms();
        let flushed = if force {
            self.remote_stream_batcher.flush_now()
        } else {
            self.remote_stream_batcher.poll_flush(now_ms)
        };
        if let Some(batch) = flushed {
            return self.commit_remote_stream_batch(&batch, cx);
        }
        if !force
            && let Some(remaining_ms) = self.remote_stream_batcher.remaining_flush_ms(now_ms)
        {
            self.schedule_remote_stream_flush(remaining_ms.max(1), cx);
        }
        false
    }

    fn commit_remote_stream_batch(
        &mut self,
        batch: &RemoteStreamBatchFlush,
        cx: &mut Context<Self>,
    ) -> bool {
        let update = batch.to_view_update();
        let Some(result) = self.store.apply_remote_thread_stream_delta(
            &batch.host_id,
            &batch.thread_id,
            &update,
        ) else {
            return false;
        };
        if batch.kind == RemoteStreamDeltaKind::AssistantText {
            // Streaming hot path (`WO-119B`): append directly into the mounted `TextViewState`
            // without rebuilding the transcript projection or touching sidebar summaries.
            self.transcript
                .text_views
                .push_stream_delta(&batch.item_id, &batch.delta, cx);
        }
        // Streaming deltas on the same message only mark `tail_changed` and NEVER inflate `new_message_count`.
        self.transcript.record_detached_tail_changed(false);
        self.transcript.apply_tail_stream_update(result);
        if let Some(display_thread) = self.store.active_display_thread() {
            self.transcript.sync_with_thread(display_thread);
        }
        true
    }

    /// Resets the transcript controller on thread switch, synchronously releasing all inactive
    /// thread `Entity<TextViewState>` instances, right-panel file preview `Entity<TextViewState>`,
    /// bounded thumbnail caches, highlight caches, selection, and popover state (`V3-11`/`V3-14`/`V3-17`).
    pub(super) fn reset_transcript_for_thread_switch(
        &mut self,
        focused_interaction_id: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(remote) = self.store.active_remote_thread.as_ref() {
            let host_id = remote.host_id.clone();
            let thread_id = remote.summary.thread_id.clone();
            self.bind_remote_stream_scope(&host_id, &thread_id);
        } else {
            self.clear_remote_stream_batch();
        }
        self.annotation_popover = None;
        self.editing_user_message = None;
        self.editing_user_message_submitting = false;
        self.hovered_prompt_anchor_index = None;
        self.pending_prompt_anchor_jump = None;
        self.pending_newer_history_thread = None;
        self.pending_library_asset_jump = None;
        self.anchor_jump_highlight = None;
        self.anchor_jump_highlight_task = None;
        self.expanded_watch_notice_raw_ids.clear();
        self.collapsed_watch_notice_ids.clear();
        self.expanded_user_messages.clear();
        self.clear_watchdog_recovered_notice();
        TextSelection::clear(window, cx);
        self.evict_inactive_thumbnail_caches(cx);
        self.transcript
            .reset_for_thread(self.store.active_display_thread(), focused_interaction_id);
        self.right_files.evict_preview_on_thread_switch();
        self.right_files.lightbox.update(cx, |lb, cx| lb.close(cx));
        self.table_lightbox.update(cx, |lb, cx| lb.close(cx));
        self.right_files.panel.focus_change_path = None;
        self.right_files.panel.presented_changes = None;
        self.right_files.panel.changes_revision =
            self.right_files.panel.changes_revision.saturating_add(1);
        self.sync_right_files_workspace_state(cx);
    }

    /// Releases cached GPUI thumbnail assets for inactive threads and unused draft images (`V3-14`).
    pub(super) fn evict_inactive_thumbnail_caches(&mut self, cx: &mut Context<Self>) {
        let old_thread_thumbs = std::mem::take(&mut self.thread_thumb_cache);
        for (sha, img) in old_thread_thumbs {
            if !self.draft_thumb_cache.contains_key(&sha) {
                img.remove_asset(cx);
            }
        }
        self.prune_unused_draft_thumbnails(cx);
    }

    /// Releases draft thumbnail assets that are no longer referenced by the active composer draft.
    pub(super) fn prune_unused_draft_thumbnails(&mut self, cx: &mut Context<Self>) {
        let active_key = self.store.active_composer_draft_key();
        let active_shas: std::collections::BTreeSet<String> = self
            .store
            .draft_images_for(active_key.as_deref())
            .iter()
            .map(|img| img.sha256.clone())
            .collect();
        let stale_keys: Vec<String> = self
            .draft_thumb_cache
            .keys()
            .filter(|sha| !active_shas.contains(*sha))
            .cloned()
            .collect();
        for sha in stale_keys {
            if let Some(img) = self.draft_thumb_cache.remove(&sha)
                && !self.thread_thumb_cache.contains_key(&sha)
            {
                img.remove_asset(cx);
            }
        }
    }

    pub(crate) fn original_image_path(&self, relative: &str) -> Option<std::path::PathBuf> {
        workbench_core::model::resolve_attachment_path(&self.attachments_dir, relative).ok()
    }

    /// Lazily loads a bounded (`<= 240px`) PNG thumbnail for one active-thread user message image.
    /// Remote sessions strictly skip local disk reads (`005` / E4).
    pub fn ensure_thread_thumbnail(
        &mut self,
        attachment: &workbench_core::model::ImageAttachment,
    ) -> Option<std::sync::Arc<gpui::Image>> {
        if self.store.active_remote_thread.is_some() {
            return None;
        }
        if let Some(cached) = self.thread_thumb_cache.get(&attachment.sha256) {
            return Some(cached.clone());
        }
        if let Some(cached) = self.draft_thumb_cache.get(&attachment.sha256) {
            self.thread_thumb_cache
                .insert(attachment.sha256.clone(), cached.clone());
            return Some(cached.clone());
        }
        let png_bytes =
            workbench_core::model::load_thumbnail_png_bytes(&self.attachments_dir, attachment)
                .ok()?;
        let img = std::sync::Arc::new(gpui::Image::from_bytes(gpui::ImageFormat::Png, png_bytes));
        self.thread_thumb_cache
            .insert(attachment.sha256.clone(), img.clone());
        Some(img)
    }

    /// Ensures bounded (`<= 240px`) PNG thumbnails are cached for the active composer draft's images.
    pub(super) fn sync_active_draft_thumbnails(&mut self, cx: &mut Context<Self>) {
        self.prune_unused_draft_thumbnails(cx);
        let active_key = self.store.active_composer_draft_key();
        let images = self.store.draft_images_for(active_key.as_deref()).to_vec();
        for att in images {
            if self.draft_thumb_cache.contains_key(&att.sha256) {
                continue;
            }
            if let Ok(png_bytes) =
                workbench_core::model::load_thumbnail_png_bytes(&self.attachments_dir, &att)
            {
                let img =
                    std::sync::Arc::new(gpui::Image::from_bytes(gpui::ImageFormat::Png, png_bytes));
                self.draft_thumb_cache.insert(att.sha256, img);
            }
        }
    }

    /// Lazily obtains or syncs the `Entity<TextViewState>` for one visible transcript message.
    pub fn ensure_message_text_view(
        &mut self,
        thread_id: &str,
        item_id: &str,
        raw_content: &str,
        is_streaming: bool,
        anchor_max_index: usize,
        cx: &mut Context<Self>,
    ) -> Entity<TextViewState> {
        self.transcript.text_views.ensure_message(
            thread_id,
            item_id,
            raw_content,
            is_streaming,
            anchor_max_index,
            cx,
        )
    }

    /// Returns distinct 1-based anchor indices referenced in a finalized assistant message.
    pub fn referenced_anchor_indices_for(&self, item_id: &str) -> Vec<usize> {
        self.transcript
            .text_views
            .get(item_id)
            .map(|entry| entry.linkified.referenced_indices.clone())
            .unwrap_or_default()
    }

    /// Returns the per-thread key isolating the in-memory `/btw` collection queue (`WO-120A`).
    pub(super) fn active_btw_queue_key(&self) -> String {
        self.store
            .active_composer_draft_key()
            .unwrap_or_else(|| "__draft__".to_string())
    }

    /// Returns the collected `/btw` queue items for the currently active thread.
    pub(super) fn active_btw_queue_items(&self) -> &[BtwQueueItem] {
        let key = self.active_btw_queue_key();
        self.btw_queues
            .get(&key)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Computes the 1-based `#N` preview index shown in the annotation popover header (`WO-120A`).
    pub(super) fn annotation_popover_preview_index(
        &self,
        popover: &PendingAnnotationPopover,
    ) -> usize {
        let active_key = self.store.active_composer_draft_key();
        let (_, noted) =
            partition_quotes_and_noted_annotations(self.store.draft_annotations_for(active_key.as_deref()));
        if let Some(edit_id) = popover.editing_annotation_id.as_deref() {
            noted
                .iter()
                .find_map(|(num, ann)| (ann.id == edit_id).then_some(*num))
                .unwrap_or(noted.len() + 1)
        } else {
            noted.len() + 1
        }
    }

    /// Directly appends a finalized text selection as a pure excerpt quote reference (empty note)
    /// into the composer quote slot without opening the annotation popover (`WO-120A`).
    pub fn add_selection_quote_to_composer(
        &mut self,
        selection: AnnotatableSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer_menu = None;
        self.thread_context_menu = None;
        self.annotation_popover = None;
        let active_key = self.store.active_composer_draft_key();
        let ann_id = format!("quote-{}", self.next_annotation_seq);
        self.next_annotation_seq = self.next_annotation_seq.saturating_add(1);
        let quote_ref = DraftAnnotation::new(
            ann_id,
            selection.target_item_id,
            selection.source_range,
            selection.quote,
            "",
        )
        .with_extra_ranges(selection.extra_ranges);
        let payload = self
            .store
            .upsert_draft_annotation(active_key.as_deref(), quote_ref);
        if self.core_handle.is_some() {
            self.schedule_draft_save(payload, cx);
        }
        TextSelection::clear(window, cx);
        self.composer_textarea
            .update(cx, |ta, cx| ta.focus(window, cx));
        self.show_toast(
            crate::theme::ToastTone::Info,
            "已加入输入框引用槽 · 点击芯片可跳回原文",
            cx,
        );
        cx.notify();
    }

    /// Collects the selected excerpt into the current thread's isolated `/btw` sidebar explain
    /// queue without issuing any network request, opens the right panel `/btw` queue view, and
    /// displays immediate feedback (`WO-120A`, execution handed off to `WO-120B`).
    pub fn enqueue_selection_for_btw(
        &mut self,
        selection: AnnotatableSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer_menu = None;
        self.thread_context_menu = None;
        self.annotation_popover = None;

        let source_label = self
            .store
            .active_display_thread()
            .and_then(|thread| {
                thread
                    .transcript
                    .iter()
                    .enumerate()
                    .find_map(|(ix, item)| {
                        if item.id() != selection.target_item_id {
                            return None;
                        }
                        let role = match item {
                            TranscriptItem::UserMessage { .. } => "你",
                            TranscriptItem::AssistantMessage { .. } => "助手",
                            _ => "消息",
                        };
                        Some(format!("{role} · 第 {} 条", ix + 1))
                    })
            })
            .or_else(|| {
                parse_file_preview_annotation_target(&selection.target_item_id)
                    .map(|path| format!("文件 · {path}"))
            })
            .unwrap_or_else(|| "会话摘录".to_string());

        let key = self.active_btw_queue_key();
        let queue = self.btw_queues.entry(key).or_default();
        let duplicate = queue.iter().any(|existing| {
            existing.target_item_id == selection.target_item_id
                && existing.source_start == selection.source_range.start
                && existing.source_end == selection.source_range.end
                && existing.quote == selection.quote
        });

        let total = if duplicate {
            queue.len()
        } else {
            let item_id = format!("btw-{}", self.next_btw_seq);
            self.next_btw_seq = self.next_btw_seq.saturating_add(1);
            queue.push(BtwQueueItem {
                id: item_id,
                target_item_id: selection.target_item_id,
                source_start: selection.source_range.start,
                source_end: selection.source_range.end,
                quote: selection.quote,
                source_label,
                extra_ranges: selection.extra_ranges,
                question: String::new(),
            });
            queue.len()
        };

        let btw_key = self.active_btw_queue_key();
        self.ensure_btw_session_state(&btw_key, window, cx);
        if let Some(sess) = self.btw_sessions.get_mut(&btw_key) {
            sess.mode = crate::right_panel::BtwPanelMode::Queue;
        }

        TextSelection::clear(window, cx);
        self.open_inspector(
            crate::right_panel::InspectorPage::Explain,
            true,
            Some(window),
            cx,
        );
        let toast_msg = if duplicate {
            format!("该片段已在侧栏解释队列中（共 {total} 条）· 尚未发送")
        } else {
            format!("已加入侧栏解释队列（共 {total} 条）· 尚未发送")
        };
        self.show_toast(crate::theme::ToastTone::Info, toast_msg, cx);
        cx.notify();
    }

    /// Lazily creates per-thread `/btw` session state + input entities with Enter bindings (`WO-120B`).
    pub(super) fn ensure_btw_session_state(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.btw_sessions.contains_key(key) {
            return;
        }
        let queue_question_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("对以上片段统一提问（可选）…")
                .clean_on_escape()
        });
        let follow_up_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("在旁白里继续追问…")
                .clean_on_escape()
        });
        let item_question_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("针对该片段补充追问，回车确认…")
                .clean_on_escape()
        });

        let sub_queue = cx.subscribe_in(
            &queue_question_input,
            window,
            |this, state, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } if !state.read(cx).is_composing() => {
                    this.submit_btw_explain(window, cx);
                }
                _ => {}
            },
        );
        let sub_follow = cx.subscribe_in(
            &follow_up_input,
            window,
            |this, state, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } if !state.read(cx).is_composing() => {
                    this.submit_btw_follow_up(window, cx);
                }
                _ => {}
            },
        );
        let sub_item = cx.subscribe_in(
            &item_question_input,
            window,
            |this, state, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } if !state.read(cx).is_composing() => {
                    this.commit_btw_item_question(window, cx);
                }
                _ => {}
            },
        );

        let state = crate::right_panel::BtwSessionState::with_inputs(
            follow_up_input,
            queue_question_input,
            item_question_input,
            vec![sub_queue, sub_follow, sub_item],
        );
        self.btw_sessions.insert(key.to_string(), state);
    }

    pub(super) fn active_btw_session(&self) -> Option<&crate::right_panel::BtwSessionState> {
        let key = self.active_btw_queue_key();
        self.btw_sessions.get(&key)
    }

    pub fn open_btw_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let key = self.active_btw_queue_key();
        self.ensure_btw_session_state(&key, window, cx);
        self.open_inspector(
            crate::right_panel::InspectorPage::Explain,
            true,
            Some(window),
            cx,
        );
        cx.notify();
    }

    pub fn set_btw_panel_mode(
        &mut self,
        mode: crate::right_panel::BtwPanelMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = self.active_btw_queue_key();
        self.ensure_btw_session_state(&key, window, cx);
        if let Some(sess) = self.btw_sessions.get_mut(&key) {
            sess.mode = mode;
        }
        cx.notify();
    }

    pub fn select_btw_harness(
        &mut self,
        harness: HarnessKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = self.active_btw_queue_key();
        self.ensure_btw_session_state(&key, window, cx);
        if let Some(sess) = self.btw_sessions.get_mut(&key) {
            sess.selected_harness = Some(harness);
        }
        cx.notify();
    }

    pub fn begin_edit_btw_item_question(
        &mut self,
        item_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = self.active_btw_queue_key();
        self.ensure_btw_session_state(&key, window, cx);
        let existing_q = self
            .btw_queues
            .get(&key)
            .and_then(|list| list.iter().find(|it| it.id == item_id))
            .map(|it| it.question.clone())
            .unwrap_or_default();
        if let Some(sess) = self.btw_sessions.get_mut(&key) {
            sess.editing_item_id = Some(item_id);
            let input = sess.item_question_input.clone();
            input.update(cx, |inp, cx| {
                inp.set_value(existing_q, window, cx);
                inp.focus(window, cx);
            });
        }
        cx.notify();
    }

    pub fn commit_btw_item_question(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let key = self.active_btw_queue_key();
        let (editing_id, text) = match self.btw_sessions.get_mut(&key) {
            Some(sess) => {
                let Some(id) = sess.editing_item_id.take() else {
                    return;
                };
                let value = sess.item_question_input.read(cx).value().trim().to_string();
                sess.item_question_input
                    .update(cx, |inp, cx| inp.set_value(String::new(), window, cx));
                (id, value)
            }
            None => return,
        };
        if let Some(list) = self.btw_queues.get_mut(&key)
            && let Some(item) = list.iter_mut().find(|it| it.id == editing_id)
        {
            item.question = text;
        }
        cx.notify();
    }

    pub fn toggle_btw_collected_excerpts(&mut self, cx: &mut Context<Self>) {
        let key = self.active_btw_queue_key();
        if let Some(sess) = self.btw_sessions.get_mut(&key) {
            sess.excerpts_collapsed = !sess.excerpts_collapsed;
            cx.notify();
        }
    }

    fn alloc_btw_request_id(&mut self) -> String {
        let seq = self.next_btw_request_seq;
        self.next_btw_request_seq = self.next_btw_request_seq.saturating_add(1);
        format!("btw-req-{seq}")
    }

    fn active_btw_thread_id(&self) -> String {
        self.store
            .active_display_thread()
            .map(|t| t.id.clone())
            .unwrap_or_else(|| self.active_btw_queue_key())
    }

    fn active_btw_model_for(&self, harness: HarnessKind) -> Option<String> {
        let thread = self.store.active_display_thread()?;
        if thread.harness == harness {
            thread
                .model_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        } else {
            None
        }
    }

    pub fn submit_btw_explain(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let key = self.active_btw_queue_key();
        self.ensure_btw_session_state(&key, window, cx);
        // Commit any open inline per-item question edit first.
        if self
            .btw_sessions
            .get(&key)
            .is_some_and(|s| s.editing_item_id.is_some())
        {
            self.commit_btw_item_question(window, cx);
        }

        let collected = self.btw_queues.get(&key).cloned().unwrap_or_default();
        let user_question = self
            .btw_sessions
            .get(&key)
            .map(|s| s.queue_question_input.read(cx).value().trim().to_string())
            .unwrap_or_default();
        if collected.is_empty() && user_question.is_empty() {
            return;
        }

        // Cancel any previously running side explain on this thread before starting a new one.
        if let Some(prev_req) = self
            .btw_sessions
            .get_mut(&key)
            .and_then(|s| s.in_flight_request_id.take())
        {
            self.dispatch_core_command(UiCommand::CancelBtwSideExplain {
                request_id: prev_req,
            });
        }

        let (snapshot_count, context_snapshot) =
            crate::right_panel::build_main_thread_context_snapshot(
                self.store.active_display_thread(),
            );
        let fallback_harness = self.store.active_harness();
        let request_id = self.alloc_btw_request_id();
        let thread_id = self.active_btw_thread_id();
        let workspace_path = self.active_session_local_path();

        let (harness, prompt) = {
            let Some(sess) = self.btw_sessions.get_mut(&key) else {
                return;
            };
            let harness = sess.effective_harness(fallback_harness);
            let prompt = sess.start_explain_session(
                request_id.clone(),
                collected,
                &user_question,
                snapshot_count,
                context_snapshot,
                harness,
            );
            sess.queue_question_input
                .update(cx, |inp, cx| inp.set_value(String::new(), window, cx));
            (harness, prompt)
        };
        let model_id = self.active_btw_model_for(harness);

        self.dispatch_core_command(UiCommand::AskBtwSideExplain {
            request_id,
            thread_id,
            workspace_path,
            harness,
            model_id,
            prompt,
        });
        self.show_toast(
            crate::theme::ToastTone::Info,
            "已基于冻结快照开启独立旁白会话 · 主会话不受影响",
            cx,
        );
        cx.notify();
    }

    pub fn submit_btw_follow_up(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let key = self.active_btw_queue_key();
        self.ensure_btw_session_state(&key, window, cx);
        let (is_streaming, question) = match self.btw_sessions.get(&key) {
            Some(sess) => (
                sess.is_streaming(),
                sess.follow_up_input.read(cx).value().trim().to_string(),
            ),
            None => return,
        };
        if is_streaming || question.is_empty() {
            return;
        }

        let request_id = self.alloc_btw_request_id();
        let thread_id = self.active_btw_thread_id();
        let workspace_path = self.active_session_local_path();
        let fallback_harness = self.store.active_harness();

        let (harness, prompt) = {
            let Some(sess) = self.btw_sessions.get_mut(&key) else {
                return;
            };
            let harness = sess.effective_harness(fallback_harness);
            let prompt = sess.append_follow_up(request_id.clone(), &question);
            sess.follow_up_input
                .update(cx, |inp, cx| inp.set_value(String::new(), window, cx));
            (harness, prompt)
        };
        let model_id = self.active_btw_model_for(harness);

        self.dispatch_core_command(UiCommand::AskBtwSideExplain {
            request_id,
            thread_id,
            workspace_path,
            harness,
            model_id,
            prompt,
        });
        cx.notify();
    }

    pub fn retry_btw_explain(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let key = self.active_btw_queue_key();
        self.ensure_btw_session_state(&key, window, cx);
        if self
            .btw_sessions
            .get(&key)
            .is_some_and(crate::right_panel::BtwSessionState::is_streaming)
        {
            return;
        }

        let request_id = self.alloc_btw_request_id();
        let thread_id = self.active_btw_thread_id();
        let workspace_path = self.active_session_local_path();
        let fallback_harness = self.store.active_harness();

        let (harness, prompt) = {
            let Some(sess) = self.btw_sessions.get_mut(&key) else {
                return;
            };
            let harness = sess.effective_harness(fallback_harness);
            let Some(prompt) = sess.prepare_retry(request_id.clone()) else {
                return;
            };
            (harness, prompt)
        };
        let model_id = self.active_btw_model_for(harness);

        self.dispatch_core_command(UiCommand::AskBtwSideExplain {
            request_id,
            thread_id,
            workspace_path,
            harness,
            model_id,
            prompt,
        });
        cx.notify();
    }

    pub fn stop_btw_explain(&mut self, cx: &mut Context<Self>) {
        let key = self.active_btw_queue_key();
        let Some(req_id) = self
            .btw_sessions
            .get(&key)
            .and_then(|s| s.in_flight_request_id.clone())
        else {
            return;
        };
        self.dispatch_core_command(UiCommand::CancelBtwSideExplain {
            request_id: req_id.clone(),
        });
        if let Some(sess) = self.btw_sessions.get_mut(&key) {
            sess.apply_finished(&req_id, false, Some("已停止旁白解释".to_string()));
        }
        cx.notify();
    }

    pub fn cite_btw_conclusion_to_main_composer(&mut self, cx: &mut Context<Self>) {
        let key = self.active_btw_queue_key();
        let ann_id = format!("btw-cite-{}", self.next_annotation_seq);
        let Some(quote_ann) = self
            .btw_sessions
            .get(&key)
            .and_then(|s| s.build_conclusion_quote_annotation(ann_id))
        else {
            self.show_toast(
                crate::theme::ToastTone::Info,
                "暂无可引用的旁白结论",
                cx,
            );
            return;
        };
        self.next_annotation_seq = self.next_annotation_seq.saturating_add(1);
        let active_key = self.store.active_composer_draft_key();
        let payload = self
            .store
            .upsert_draft_annotation(active_key.as_deref(), quote_ann);
        if self.core_handle.is_some() {
            self.schedule_draft_save(payload, cx);
        }
        self.show_toast(
            crate::theme::ToastTone::Success,
            "已将旁白结论作为引用加入主输入框 · 发送前不会写入主会话",
            cx,
        );
        cx.notify();
    }

    pub fn close_and_clear_btw_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let key = self.active_btw_queue_key();
        let cancelled_request_id = if let Some(sess) = self.btw_sessions.get_mut(&key) {
            let in_flight = sess.reset_and_clear();
            sess.queue_question_input
                .update(cx, |inp, cx| inp.set_value(String::new(), window, cx));
            sess.follow_up_input
                .update(cx, |inp, cx| inp.set_value(String::new(), window, cx));
            sess.item_question_input
                .update(cx, |inp, cx| inp.set_value(String::new(), window, cx));
            in_flight
        } else {
            None
        };
        if let Some(in_flight) = cancelled_request_id {
            self.dispatch_core_command(UiCommand::CancelBtwSideExplain {
                request_id: in_flight,
            });
        }
        self.btw_queues.remove(&key);
        self.show_toast(
            crate::theme::ToastTone::Info,
            "已关闭旁白会话并清空收集队列",
            cx,
        );
        cx.notify();
    }

    pub fn remove_btw_queue_item(&mut self, item_id: String, cx: &mut Context<Self>) {
        let key = self.active_btw_queue_key();
        if let Some(list) = self.btw_queues.get_mut(&key) {
            list.retain(|item| item.id != item_id);
            if list.is_empty() {
                self.btw_queues.remove(&key);
            }
            cx.notify();
        }
    }

    pub fn clear_btw_queue(&mut self, cx: &mut Context<Self>) {
        let key = self.active_btw_queue_key();
        if self.btw_queues.remove(&key).is_some() {
            self.show_toast(crate::theme::ToastTone::Info, "已清空侧栏解释队列", cx);
            cx.notify();
        }
    }

    pub fn jump_to_btw_queue_item(&mut self, item_id: &str, cx: &mut Context<Self>) {
        let Some(item) = self
            .active_btw_queue_items()
            .iter()
            .find(|it| it.id == item_id)
            .cloned()
        else {
            return;
        };
        let jump_ann = item.to_jump_annotation();
        self.jump_to_annotation_target(&jump_ann, cx);
    }

    /// Toggles collapsed/expanded state for the composer's pending Annotation Shelf (`WO-120A`).
    pub fn toggle_annotation_shelf_collapsed(&mut self, cx: &mut Context<Self>) {
        let key = self.active_btw_queue_key();
        if !self.annotation_shelf_collapsed.remove(&key) {
            self.annotation_shelf_collapsed.insert(key);
        }
        cx.notify();
    }

    pub fn is_annotation_shelf_collapsed(&self) -> bool {
        let key = self.active_btw_queue_key();
        self.annotation_shelf_collapsed.contains(&key)
    }

    /// Removes all noted annotations from the active draft while preserving pure quote references.
    pub fn clear_draft_noted_annotations(&mut self, cx: &mut Context<Self>) {
        let active_key = self.store.active_composer_draft_key();
        let noted_ids: Vec<String> = self
            .store
            .draft_annotations_for(active_key.as_deref())
            .iter()
            .filter(|a| !a.is_quote_only())
            .map(|a| a.id.clone())
            .collect();
        if noted_ids.is_empty() {
            return;
        }
        let mut last_payload = None;
        for id in noted_ids {
            if self.transcript.focused_annotation_id.as_deref() == Some(id.as_str()) {
                self.transcript.focused_annotation_id = None;
            }
            if let Some(p) = self.store.remove_draft_annotation(active_key.as_deref(), &id) {
                last_payload = Some(p);
            }
        }
        if let Some(payload) = last_payload
            && self.core_handle.is_some()
        {
            self.schedule_draft_save(payload, cx);
        }
        self.close_empty_tray_menu_if_needed();
        self.show_toast(crate::theme::ToastTone::Info, "已清空待发批注", cx);
        cx.notify();
    }

    pub fn toggle_sent_annotation_quote_expanded(&mut self, key: String, cx: &mut Context<Self>) {
        if !self.expanded_sent_annotation_quotes.remove(&key) {
            self.expanded_sent_annotation_quotes.insert(key);
        }
        cx.notify();
    }

    pub fn expanded_sent_annotation_quotes_for(
        &self,
        item_id: &str,
    ) -> std::collections::BTreeSet<String> {
        let prefix = format!("{item_id}:");
        self.expanded_sent_annotation_quotes
            .iter()
            .filter(|k| k.starts_with(&prefix))
            .cloned()
            .collect()
    }

    /// Opens the floating annotation input popover from a finalized-message selection (`V3-11`).
    pub fn open_annotation_popover_from_selection(
        &mut self,
        selection: AnnotatableSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer_menu = None;
        self.thread_context_menu = None;
        self.annotation_popover = Some(PendingAnnotationPopover {
            editing_annotation_id: None,
            target_item_id: selection.target_item_id,
            source_range: selection.source_range,
            extra_ranges: selection.extra_ranges,
            quote: selection.quote,
            anchor_point: selection.anchor_point,
        });
        self.annotation_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    /// Opens the floating inline annotation input bubble to edit an existing draft annotation.
    pub fn open_edit_draft_annotation(
        &mut self,
        annotation_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let viewport = window.viewport_size();
        let anchor_point = point(
            px((f32::from(viewport.width) * 0.5 - 220.0).max(24.0)),
            px((f32::from(viewport.height) - 180.0).max(80.0)),
        );
        self.open_edit_draft_annotation_at(annotation_id, anchor_point, window, cx);
    }

    /// Opens the floating inline annotation input bubble anchored near `anchor_point`
    /// so clicking a composer annotation capsule edits it directly in place (`WO-050` AC-2).
    pub fn open_edit_draft_annotation_at(
        &mut self,
        annotation_id: String,
        anchor_point: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let active_key = self.store.active_composer_draft_key();
        let Some(existing) = self
            .store
            .draft_annotations_for(active_key.as_deref())
            .iter()
            .find(|a| a.id == annotation_id)
            .cloned()
        else {
            return;
        };
        self.composer_menu = None;
        self.thread_context_menu = None;
        self.annotation_popover = Some(PendingAnnotationPopover {
            editing_annotation_id: Some(existing.id.clone()),
            target_item_id: existing.target_item_id.clone(),
            source_range: existing.primary_range(),
            extra_ranges: existing.extra_ranges.clone(),
            quote: existing.quote.clone(),
            anchor_point,
        });
        let note = existing.note;
        self.annotation_input.update(cx, |input, cx| {
            input.set_value(note, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub fn cancel_annotation_popover(&mut self, cx: &mut Context<Self>) {
        if self.annotation_popover.take().is_some() {
            cx.notify();
        }
    }

    /// Confirms the active annotation popover, updates the versioned draft, persists it via
    /// `SaveDraft`, clears temporary selection, and lets `TextViewState::set_range_highlights`
    /// paint the persistent highlight on the target source range (`V3-11`).
    pub fn confirm_annotation_popover(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.annotation_input.read(cx).is_composing() {
            return;
        }
        let note = self.annotation_input.read(cx).value().trim().to_string();
        if note.is_empty() {
            return;
        }
        let Some(popover) = self.annotation_popover.take() else {
            return;
        };
        let active_key = self.store.active_composer_draft_key();
        let payload = if let Some(edit_id) = popover.editing_annotation_id {
            self.store
                .update_draft_annotation_note(active_key.as_deref(), &edit_id, note)
        } else {
            let ann_id = format!("ann-{}", self.next_annotation_seq);
            self.next_annotation_seq = self.next_annotation_seq.saturating_add(1);
            let ann = DraftAnnotation::new(
                ann_id.clone(),
                popover.target_item_id,
                popover.source_range,
                popover.quote,
                note,
            )
            .with_extra_ranges(popover.extra_ranges);
            self.transcript.focused_annotation_id = Some(ann_id);
            Some(
                self.store
                    .upsert_draft_annotation(active_key.as_deref(), ann),
            )
        };
        if let Some(payload) = payload
            && self.core_handle.is_some()
        {
            self.schedule_draft_save(payload, cx);
        }
        self.annotation_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        TextSelection::clear(window, cx);
        self.composer_textarea
            .update(cx, |ta, cx| ta.focus(window, cx));
        cx.notify();
    }

    /// Removes one draft annotation card by ID, bumping `draft_version` and clearing its highlight.
    pub fn remove_draft_annotation(&mut self, annotation_id: String, cx: &mut Context<Self>) {
        if self.transcript.focused_annotation_id.as_deref() == Some(annotation_id.as_str()) {
            self.transcript.focused_annotation_id = None;
        }
        let active_key = self.store.active_composer_draft_key();
        if let Some(payload) = self
            .store
            .remove_draft_annotation(active_key.as_deref(), &annotation_id)
            && self.core_handle.is_some()
        {
            self.schedule_draft_save(payload, cx);
        }
        self.close_empty_tray_menu_if_needed();
        cx.notify();
    }

    /// Jumps to the target source excerpt of a draft annotation card by 0-based index.
    pub fn jump_to_draft_annotation(&mut self, index: usize, cx: &mut Context<Self>) {
        let active_key = self.store.active_composer_draft_key();
        let Some(ann) = self
            .store
            .draft_annotations_for(active_key.as_deref())
            .get(index)
            .cloned()
        else {
            return;
        };
        self.jump_to_annotation_target(&ann, cx);
    }

    /// Jumps to the target source excerpt of a draft annotation by its annotation ID.
    pub fn jump_to_draft_annotation_by_id(&mut self, annotation_id: &str, cx: &mut Context<Self>) {
        let active_key = self.store.active_composer_draft_key();
        let Some(ann) = self
            .store
            .draft_annotations_for(active_key.as_deref())
            .iter()
            .find(|a| a.id == annotation_id)
            .cloned()
        else {
            return;
        };
        self.jump_to_annotation_target(&ann, cx);
    }

    /// Jumps from an inline `[#N]` anchor link or capsule inside `assistant_item_id` back to the
    /// annotated source range using `ListState::scroll_to` + `TextViewState::reveal_range`.
    pub fn jump_to_message_annotation_anchor(
        &mut self,
        assistant_item_id: &str,
        anchor_index: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(ann_idx) = anchor_index.checked_sub(1) else {
            return;
        };
        let Some(ann) = self.store.active_display_thread().and_then(|thread| {
            resolve_numbered_assistant_annotations(&thread.transcript, assistant_item_id)
                .get(ann_idx)
                .cloned()
        }) else {
            return;
        };
        self.jump_to_annotation_target(&ann, cx);
    }

    /// Scrolls the transcript list to `ann.target_item_id`, ensures its `TextViewState` exists,
    /// highlights the annotation, and calls `TextViewState::reveal_range` on the exact excerpt.
    /// For `file-preview:<path>` annotations (`V3-17`), switches to the right-panel "文件" tab
    /// and reveals the range inside the previewed Markdown/code document.
    pub fn jump_to_annotation_target(&mut self, ann: &DraftAnnotation, cx: &mut Context<Self>) {
        if ann.target_item_id == crate::right_panel::BTW_CONCLUSION_TARGET_ID {
            self.open_inspector(crate::right_panel::InspectorPage::Explain, true, None, cx);
            self.show_toast(
                crate::theme::ToastTone::Info,
                "该引用来自侧栏 /btw 旁白解释结论",
                cx,
            );
            return;
        }
        if let Some(file_path) = parse_file_preview_annotation_target(&ann.target_item_id) {
            self.transcript.focused_annotation_id = Some(ann.id.clone());
            self.open_file_preview_for_annotation_jump(
                file_path.to_string(),
                ann.primary_range(),
                cx,
            );
            return;
        }
        let target_lookup = self.store.active_display_thread().and_then(|thread| {
            let row_ix = thread
                .transcript
                .iter()
                .position(|item| item.id() == ann.target_item_id)?;
            let (raw_content, is_streaming, anchor_max) = match &thread.transcript[row_ix] {
                TranscriptItem::AssistantMessage {
                    id,
                    content,
                    is_streaming,
                    ..
                } => {
                    let max_idx = if *is_streaming {
                        0
                    } else {
                        resolve_numbered_assistant_annotations(&thread.transcript, id).len()
                    };
                    (content.clone(), *is_streaming, max_idx)
                }
                TranscriptItem::UserMessage { content, .. } => (content.clone(), false, 0),
                _ => return None,
            };
            Some((
                thread.id.clone(),
                row_ix,
                raw_content,
                is_streaming,
                anchor_max,
            ))
        });

        let Some((thread_id, row_ix, raw_content, is_streaming, anchor_max)) = target_lookup else {
            // C5: Distinguish missing unloaded history page from truly unavailable/stale quote.
            let has_more_history = self
                .store
                .active_thread()
                .is_some_and(|t| t.has_more_history());
            if has_more_history {
                self.show_toast(
                    crate::theme::ToastTone::Info,
                    "批注目标位于更早历史中，正在加载更早页…",
                    cx,
                );
                self.load_earlier_history(cx);
            } else {
                self.show_toast(
                    crate::theme::ToastTone::Error,
                    "当前视图中未找到该批注对应的消息",
                    cx,
                );
            }
            return;
        };

        if let Some(thread) = self.store.active_display_thread() {
            self.transcript
                .scroll_to_transcript_item_in_thread(thread, row_ix, true);
        } else {
            self.transcript.scroll_to_item(row_ix);
        }
        self.transcript.focused_annotation_id = Some(ann.id.clone());
        let _ = self.transcript.text_views.ensure_message(
            &thread_id,
            &ann.target_item_id,
            &raw_content,
            is_streaming,
            anchor_max,
            cx,
        );
        self.transcript.text_views.reveal_source_range(
            &ann.target_item_id,
            ann.primary_range(),
            cx,
        );
        cx.notify();
    }

    pub fn toggle_agy_plan_expanded(&mut self, thread_id: String, cx: &mut Context<Self>) {
        // Execution plan now expands cleanly in the bottom composer shelf (`WO-050` AC-3);
        // keep legacy top-strip popover closed so two plan dropdowns never appear at once.
        self.expanded_agy_plan_threads.clear();
        self.toggle_composer_plan_expanded(thread_id, cx);
    }

    pub fn toggle_agy_background_card_expanded(&mut self, cx: &mut Context<Self>) {
        self.agy_background_card_expanded = !self.agy_background_card_expanded;
        cx.notify();
    }

    /// Scrolls the active thread's virtual transcript list to reveal a tool card by `tool_item_id` (`V3-13`).
    /// Automatically expands the enclosing tool-call group when the target item is folded (`WO-005`).
    pub fn jump_to_transcript_tool_item(
        &mut self,
        tool_item_id: String,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(row_ix) = resolve_transcript_tool_item_index(&self.store, &tool_item_id) else {
            return false;
        };
        if let Some(thread) = self.store.active_display_thread() {
            self.transcript
                .scroll_to_transcript_item_in_thread(thread, row_ix, true);
        } else {
            self.transcript.scroll_to_item(row_ix);
        }
        cx.notify();
        true
    }

    /// Toggles collapsed/expanded state for a grouped run of adjacent tool calls (`WO-005`).
    pub fn toggle_tool_group(
        &mut self,
        thread_id: String,
        group_key: String,
        cx: &mut Context<Self>,
    ) {
        self.transcript.toggle_tool_group(
            &thread_id,
            &group_key,
            self.store.active_display_thread(),
        );
        cx.notify();
    }

    pub fn is_tool_group_expanded(&self, thread_id: &str, group_key: &str) -> bool {
        self.transcript.is_tool_group_expanded(thread_id, group_key)
    }

    /// Toggles collapsed/expanded state for one turn's isolated thinking & execution process (`WO-006`).
    pub fn toggle_turn_process(
        &mut self,
        thread_id: String,
        turn_key: String,
        cx: &mut Context<Self>,
    ) {
        self.transcript.toggle_turn_process(
            &thread_id,
            &turn_key,
            self.store.active_display_thread(),
        );
        cx.notify();
    }

    pub fn is_turn_process_expanded(&self, thread_id: &str, turn_key: &str) -> bool {
        self.transcript
            .is_turn_process_expanded(thread_id, turn_key)
    }

    pub(crate) fn open_watch_target(
        &mut self,
        target: &crate::thread::watch_notice::WatchTarget,
        handle: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match resolve_watch_target_action(&self.store, self.core_handle.is_some(), target, handle) {
            WatchTargetAction::InspectApproval {
                host,
                workspace,
                thread,
                interaction,
            } => {
                if !self.focus_inspector_target(
                    host.as_deref(),
                    workspace.as_deref(),
                    &thread,
                    &interaction,
                    window,
                    cx,
                ) {
                    self.show_toast(
                        crate::theme::ToastTone::Warning,
                        "该请求已失效或正在处理，请核对待处理列表",
                        cx,
                    );
                }
            }
            WatchTargetAction::OpenLocalThread { thread_id } => {
                self.select_thread(thread_id, None, window, cx);
            }
            WatchTargetAction::OpenRemoteThread {
                host_id,
                thread_id,
                shared_workspace_id,
            } => {
                self.open_remote_thread(host_id, thread_id, shared_workspace_id, window, cx);
            }
            WatchTargetAction::Warn(message) => {
                self.show_toast(crate::theme::ToastTone::Warning, message, cx);
            }
        }
    }

    pub fn is_watch_notice_raw_expanded(&self, item_id: &str) -> bool {
        self.expanded_watch_notice_raw_ids.contains(item_id)
    }

    pub fn toggle_watch_notice_raw(
        &mut self,
        thread_id: String,
        item_id: String,
        cx: &mut Context<Self>,
    ) {
        if !self.expanded_watch_notice_raw_ids.remove(&item_id) {
            self.expanded_watch_notice_raw_ids.insert(item_id.clone());
        }
        if let Some(thread) = self
            .store
            .active_display_thread()
            .filter(|t| t.id == thread_id)
            && let Some(ix) = thread.find_transcript_item_index(&item_id)
        {
            self.transcript
                .remeasure_transcript_item_in_thread(thread, ix);
        }
        cx.notify();
    }

    pub fn is_watch_notice_collapsed(&self, item_id: &str) -> bool {
        self.collapsed_watch_notice_ids.contains(item_id)
    }

    pub fn toggle_watch_notice_collapsed(
        &mut self,
        thread_id: String,
        item_id: String,
        cx: &mut Context<Self>,
    ) {
        if !self.collapsed_watch_notice_ids.remove(&item_id) {
            self.collapsed_watch_notice_ids.insert(item_id.clone());
        }
        if let Some(thread) = self
            .store
            .active_display_thread()
            .filter(|t| t.id == thread_id)
            && let Some(ix) = thread.find_transcript_item_index(&item_id)
        {
            self.transcript
                .remeasure_transcript_item_in_thread(thread, ix);
        }
        cx.notify();
    }

    pub fn is_user_message_expanded(&self, item_id: &str) -> bool {
        self.expanded_user_messages.contains(item_id)
    }

    pub fn toggle_user_message_fold(
        &mut self,
        thread_id: String,
        item_id: String,
        cx: &mut Context<Self>,
    ) {
        if !self.expanded_user_messages.remove(&item_id) {
            self.expanded_user_messages.insert(item_id.clone());
        }
        if let Some(thread) = self
            .store
            .active_display_thread()
            .filter(|t| t.id == thread_id)
            && let Some(ix) = thread.find_transcript_item_index(&item_id)
        {
            self.transcript
                .remeasure_transcript_item_in_thread(thread, ix);
        }
        cx.notify();
    }

    pub(crate) fn transcript_display_row_at(
        &self,
        thread: &workbench_core::model::ThreadSummary,
        display_ix: usize,
    ) -> Option<(crate::thread::TranscriptDisplayRow, usize)> {
        self.transcript.display_row_at(thread, display_ix)
    }

    /// Scrolls the active thread to the currently targeted full-text search hit message and calls
    /// `TextViewState::reveal_range` on the matched source span (`V3-16`).
    pub(super) fn reveal_active_search_jump_target(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(row_ix) = self.store.resolve_active_search_jump_index() else {
            return false;
        };
        let lookup = self.store.active_display_thread().and_then(|thread| {
            let item = thread.transcript.get(row_ix)?;
            let jump = self.store.active_search_jump.as_ref()?;
            let (item_id, raw_content, is_streaming, anchor_max) = match item {
                TranscriptItem::AssistantMessage {
                    id,
                    content,
                    is_streaming,
                    ..
                } => {
                    let max_idx = if *is_streaming {
                        0
                    } else {
                        resolve_numbered_assistant_annotations(&thread.transcript, id).len()
                    };
                    (id.clone(), content.clone(), *is_streaming, max_idx)
                }
                TranscriptItem::UserMessage { id, content, .. } => {
                    (id.clone(), content.clone(), false, 0)
                }
                _ => return None,
            };
            let source_range = jump
                .source_highlight
                .as_ref()
                .map(|span| span.as_range())
                .filter(|r| {
                    r.start < r.end
                        && r.end <= raw_content.len()
                        && raw_content.is_char_boundary(r.start)
                        && raw_content.is_char_boundary(r.end)
                })
                .or_else(|| {
                    let terms = split_search_terms(&jump.query);
                    find_highlight_spans(&raw_content, &terms)
                        .into_iter()
                        .next()
                        .map(|s| s.as_range())
                });
            Some((
                thread.id.clone(),
                item_id,
                raw_content,
                is_streaming,
                anchor_max,
                source_range,
            ))
        });

        if let Some(thread) = self.store.active_display_thread() {
            self.transcript
                .scroll_to_transcript_item_in_thread(thread, row_ix, true);
            self.transcript
                .remeasure_transcript_item_in_thread(thread, row_ix);
        } else {
            self.transcript.scroll_to_item(row_ix);
        }
        if let Some((thread_id, item_id, raw_content, is_streaming, anchor_max, source_range)) =
            lookup
        {
            let _ = self.transcript.text_views.ensure_message(
                &thread_id,
                &item_id,
                &raw_content,
                is_streaming,
                anchor_max,
                cx,
            );
            if let Some(range) = source_range {
                self.transcript
                    .text_views
                    .reveal_source_range(&item_id, range, cx);
            }
        }
        true
    }

    pub fn on_transcript_scrolled(&mut self, cx: &mut Context<Self>) {
        self.transcript
            .sync_scroll_anchor(self.store.active_display_thread());
        cx.notify();
    }

    pub fn jump_transcript_to_bottom(&mut self, cx: &mut Context<Self>) {
        if self.core_handle.is_some()
            && let Some(remote) = self.store.active_remote_thread.clone()
            && remote.thread.has_newer_history
        {
            self.pending_prompt_anchor_jump = None;
            self.pending_newer_history_thread = None;
            self.pending_history_anchor = None;
            self.store.set_active_search_jump(None);
            self.dispatch_core_command(UiCommand::OpenRemoteThread {
                host_id: remote.host_id,
                thread_id: remote.summary.thread_id,
                shared_workspace_id: Some(remote.shared_workspace_id),
                tail_limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
                stream_queue_capacity: None,
            });
            cx.notify();
            return;
        }
        let reload_tail_tid = if self.core_handle.is_some()
            && self.store.active_remote_thread.is_none()
        {
            self.store
                .active_thread()
                .filter(|t| t.has_newer_history && !WorkbenchStore::is_optimistic_thread_id(&t.id))
                .map(|t| t.id.clone())
        } else {
            None
        };
        if let Some(thread_id) = reload_tail_tid {
            self.pending_prompt_anchor_jump = None;
            self.pending_newer_history_thread = None;
            self.pending_history_anchor = None;
            self.store.set_active_search_jump(None);
            self.dispatch_core_command(UiCommand::SelectThread {
                thread_id,
                tail_limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
            });
            cx.notify();
            return;
        }
        self.transcript.jump_to_bottom();
        cx.notify();
    }

    /// Requests the lightweight full list of real user-prompt anchors from SQLite for `thread_id`
    /// (`WO-028`). Safe no-op in pure in-memory mode or for optimistic/remote threads.
    pub(super) fn request_thread_prompt_anchors(&mut self, thread_id: &str) {
        if self.core_handle.is_none()
            || self.store.active_remote_thread.is_some()
            || WorkbenchStore::is_optimistic_thread_id(thread_id)
        {
            return;
        }
        self.dispatch_core_command(UiCommand::LoadThreadPromptAnchors {
            thread_id: thread_id.to_string(),
        });
    }

    /// Scrolls the active thread's virtual list to a loaded user prompt anchor and triggers a
    /// temporary visual highlight on the target user bubble (`WO-028`).
    pub(super) fn reveal_and_highlight_prompt_anchor(
        &mut self,
        thread_id: &str,
        item_id: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(row_ix) = self
            .store
            .active_display_thread()
            .filter(|t| t.id == thread_id)
            .and_then(|t| t.find_transcript_item_index(item_id))
        else {
            return false;
        };
        if let Some(thread) = self.store.active_display_thread() {
            self.transcript
                .scroll_to_transcript_item_in_thread(thread, row_ix, true);
        } else {
            self.transcript.scroll_to_item(row_ix);
        }
        let target_tid = thread_id.to_string();
        let target_id = item_id.to_string();
        self.anchor_jump_highlight = Some((target_tid.clone(), target_id.clone()));
        if let Some(thread) = self.store.active_display_thread() {
            self.transcript
                .remeasure_transcript_item_in_thread(thread, row_ix);
        }
        self.anchor_jump_highlight_task = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(ANCHOR_JUMP_HIGHLIGHT_DURATION)
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this
                    .anchor_jump_highlight
                    .as_ref()
                    .is_some_and(|(tid, iid)| tid == &target_tid && iid == &target_id)
                {
                    this.anchor_jump_highlight = None;
                    this.anchor_jump_highlight_task = None;
                    cx.notify();
                }
            });
        }));
        cx.notify();
        true
    }

    /// Jumps to a real user prompt anchor clicked on the right Prompt Anchor Rail (`WO-028`).
    ///
    /// - If already loaded in `thread.transcript`, scrolls directly to its display row and
    ///   flashes the target user bubble.
    /// - If older than `earliest_loaded_seq`, records `pending_prompt_anchor_jump` and dispatches
    ///   `UiCommand::LoadTranscriptUntilSeq` so the full intermediate history prepends in one
    ///   batch and automatically scrolls + highlights upon arrival.
    pub fn jump_to_prompt_anchor(
        &mut self,
        anchor: workbench_core::model::ThreadPromptAnchor,
        cx: &mut Context<Self>,
    ) {
        let Some((thread_id, already_loaded, earliest_loaded_seq, is_remote)) =
            self.store.active_display_thread().map(|thread| {
                (
                    thread.id.clone(),
                    thread.find_transcript_item_index(&anchor.item_id).is_some(),
                    thread.earliest_loaded_seq,
                    self.store.active_remote_thread.is_some(),
                )
            })
        else {
            return;
        };

        self.hovered_prompt_anchor_index = None;

        if already_loaded {
            self.pending_prompt_anchor_jump = None;
            let _ = self.reveal_and_highlight_prompt_anchor(&thread_id, &anchor.item_id, cx);
            return;
        }

        if self.core_handle.is_some() && !is_remote {
            self.pending_history_anchor = None;
            self.pending_newer_history_thread = None;
            self.pending_prompt_anchor_jump =
                Some((thread_id.clone(), anchor.item_id.clone(), anchor.item_seq));
            if let Some(before_seq) = earliest_loaded_seq
                && anchor.item_seq < before_seq
            {
                self.dispatch_core_command(UiCommand::LoadTranscriptUntilSeq {
                    thread_id,
                    target_seq: anchor.item_seq,
                    before_seq,
                });
            } else {
                self.store.set_active_search_jump(None);
                self.dispatch_core_command(UiCommand::SelectThreadAtSeq {
                    thread_id,
                    target_seq: anchor.item_seq,
                    tail_limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
                });
            }
            cx.notify();
            return;
        }

        if !is_remote {
            let prepended = self
                .store
                .load_earlier_history_until_item(&thread_id, &anchor.item_id);
            if prepended > 0
                && let Some(thread) = self.store.active_display_thread()
            {
                self.transcript
                    .apply_history_prepend(thread, prepended, None);
            }
            let _ = self.reveal_and_highlight_prompt_anchor(&thread_id, &anchor.item_id, cx);
        }
    }

    pub fn load_earlier_history(&mut self, cx: &mut Context<Self>) {
        if let Some(remote) = self.store.active_remote_thread.clone() {
            let pending_key = remote.draft_key();
            if self
                .pending_history_anchor
                .as_ref()
                .is_some_and(|(pending_tid, _)| pending_tid == &pending_key)
            {
                return;
            }
            if !remote.thread.has_older_history {
                return;
            }
            let Some(before_seq) = remote.thread.earliest_loaded_seq else {
                return;
            };
            let fallback_top = self.transcript.top_anchor_snapshot(&remote.thread);
            if self.core_handle.is_some() {
                self.pending_history_anchor = Some((pending_key, fallback_top));
                self.dispatch_core_command(UiCommand::LoadRemoteTranscriptPage {
                    host_id: remote.host_id,
                    thread_id: remote.summary.thread_id,
                    shared_workspace_id: Some(remote.shared_workspace_id),
                    before_seq: Some(before_seq),
                    after_seq: None,
                    limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
                });
                cx.notify();
            }
            return;
        }

        let Some(thread_id) = self.store.active_thread_id.clone() else {
            return;
        };
        if self
            .pending_history_anchor
            .as_ref()
            .is_some_and(|(pending_tid, _)| pending_tid == &thread_id)
        {
            return;
        }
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

    pub(crate) fn maybe_auto_load_earlier_on_scroll(
        &mut self,
        event: &gpui::ScrollEvent,
        cx: &mut Context<Self>,
    ) {
        let delta_y: f32 = event.delta.pixel_delta(gpui::px(20.)).y.into();
        let target = if let Some(ref remote) = self.store.active_remote_thread {
            Some((
                remote.draft_key(),
                remote.thread.has_more_history(),
                remote.thread.has_newer_history,
            ))
        } else {
            self.store.active_thread().map(|thread| {
                (
                    thread.id.clone(),
                    thread.has_more_history(),
                    thread.has_newer_history,
                )
            })
        };
        let Some((pending_key, has_older, has_newer)) = target else {
            return;
        };
        let already_loading = self
            .pending_history_anchor
            .as_ref()
            .is_some_and(|(pending_tid, _)| pending_tid == &pending_key);
        if should_auto_load_earlier_on_scroll(
            delta_y,
            self.transcript.is_at_top_boundary(),
            has_older,
            already_loading,
        ) {
            self.load_earlier_history(cx);
            return;
        }
        self.maybe_auto_load_newer_on_scroll(delta_y, has_newer, cx);
    }

    pub(crate) fn maybe_auto_load_newer_on_scroll(
        &mut self,
        delta_y: f32,
        has_newer_history: bool,
        cx: &mut Context<Self>,
    ) {
        if self.core_handle.is_none() {
            return;
        }
        if let Some(remote) = self.store.active_remote_thread.clone() {
            let Some(latest_loaded_seq) = remote.thread.latest_loaded_seq else {
                return;
            };
            let pending_key = remote.draft_key();
            let already_loading = self.pending_newer_history_thread.as_deref()
                == Some(pending_key.as_str());
            if should_auto_load_newer_on_scroll(
                delta_y,
                self.transcript.is_at_bottom_boundary(),
                has_newer_history,
                already_loading,
            ) {
                self.pending_newer_history_thread = Some(pending_key);
                self.dispatch_core_command(UiCommand::LoadRemoteTranscriptPage {
                    host_id: remote.host_id,
                    thread_id: remote.summary.thread_id,
                    shared_workspace_id: Some(remote.shared_workspace_id),
                    before_seq: None,
                    after_seq: Some(latest_loaded_seq),
                    limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
                });
                cx.notify();
            }
            return;
        }
        let Some((thread_id, latest_loaded_seq)) = self
            .store
            .active_thread()
            .and_then(|thread| Some((thread.id.clone(), thread.latest_loaded_seq?)))
        else {
            return;
        };
        let already_loading = self.pending_newer_history_thread.as_deref()
            == Some(thread_id.as_str());
        if should_auto_load_newer_on_scroll(
            delta_y,
            self.transcript.is_at_bottom_boundary(),
            has_newer_history,
            already_loading,
        ) {
            self.pending_newer_history_thread = Some(thread_id.clone());
            self.dispatch_core_command(UiCommand::LoadNewerTranscriptPage {
                thread_id,
                after_seq: latest_loaded_seq,
                limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
            });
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
        if feedback_key == "header-session-id" {
            self.show_toast(crate::theme::ToastTone::Success, "已复制会话 ID", cx);
        } else {
            self.transcript.mark_copied(feedback_key, cx);
            cx.notify();
        }
    }

    pub fn clear_copied_feedback(&mut self, cx: &mut Context<Self>) {
        self.transcript.clear_copied_feedback();
        cx.notify();
    }

    /// Expands the right inspector panel and jumps directly to the "改动" subpage (`005` / E1 + E2).
    pub fn open_right_panel_changes(
        &mut self,
        focus_diff_paths: &[String],
        cx: &mut Context<Self>,
    ) {
        self.right_files.panel.change_source = crate::right_panel::ChangeSource::Confirmed;
        self.right_files.panel.focus_change_path = focus_diff_paths.first().cloned();
        for path in focus_diff_paths {
            self.collapsed_diff_files.remove(path);
        }
        self.open_inspector(crate::right_panel::InspectorPage::Changes, true, None, cx);
    }

    /// Expands the right inspector panel and jumps directly to the "后台任务" subpage (`005` / E1 + E3).
    pub fn open_right_panel_session_background(&mut self, cx: &mut Context<Self>) {
        self.agy_background_card_expanded = true;
        self.open_inspector(
            crate::right_panel::InspectorPage::Background,
            true,
            None,
            cx,
        );
    }

    fn lock_tool_anchor(&mut self, row: usize) {
        let Some(thread) = self.store.active_display_thread() else {
            return;
        };
        let top = self.transcript.top_anchor_snapshot(thread);
        self.transcript.list_state.pause_following_tail();
        if let Some((id, offset)) = top {
            self.transcript
                .scroll_anchor
                .on_user_scroll(false, Some(&id), offset);
        }
        self.transcript
            .remeasure_transcript_item_in_thread(thread, row);
    }

    pub(crate) fn tool_output_position(&self, id: &str) -> (usize, gpui::UniformListScrollHandle) {
        self.transcript
            .tool_pages
            .get(id)
            .cloned()
            .unwrap_or_default()
    }

    pub(crate) fn load_more_tool_output(
        &mut self,
        thread_id: &str,
        tool_id: &str,
        end: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(thread) = self
            .store
            .active_display_thread()
            .filter(|t| t.id == thread_id)
        else {
            return;
        };
        let Some(row) = thread.find_transcript_item_index(tool_id) else {
            return;
        };
        let Some(TranscriptItem::ToolCall(record)) = thread.transcript.get(row) else {
            return;
        };
        let text = crate::cards::output_text(&record.payload);
        let page = self
            .transcript
            .tool_pages
            .entry(tool_id.to_owned())
            .or_default();
        if !record.expanded || end <= page.0 || !text.is_char_boundary(end) {
            return;
        }
        // Reveal the unread part of the *resident* slice before asking SQLite for more.
        // Advancing before dispatch makes a second click on the same cursor a no-op.
        let fetch = end == text.len();
        if fetch
            && (self.core_handle.is_none()
                || self.store.active_remote_thread.is_some()
                || !self.store.payload_slices.get(tool_id).is_some_and(|s| {
                    s.thread_id == thread_id
                        && s.has_more
                        && s.next_cursor == end
                        && matches!(s.range, PayloadSliceRange::Bytes { .. })
                }))
        {
            return;
        }
        let previous = page.0;
        page.0 = end;
        self.lock_tool_anchor(row);
        if fetch
            && let Err(error) = self.try_dispatch_core_command(UiCommand::LoadPayloadChunk {
                thread_id: thread_id.to_owned(),
                item_id: tool_id.to_owned(),
                range: PayloadSliceRange::Bytes {
                    offset: end,
                    limit: INITIAL_PAYLOAD_CHUNK_BYTES,
                },
            })
        {
            if let Some(page) = self.transcript.tool_pages.get_mut(tool_id) {
                page.0 = previous;
            }
            self.show_toast(crate::theme::ToastTone::Error, error, cx);
        }
        cx.notify();
    }

    pub fn toggle_tool_call(&mut self, thread_id: String, tool_id: String, cx: &mut Context<Self>) {
        let Some(row) = self.store.toggle_tool_call(&thread_id, &tool_id) else {
            return;
        };
        let Some(thread) = self
            .store
            .active_display_thread()
            .filter(|t| t.id == thread_id)
        else {
            return;
        };
        let Some(TranscriptItem::ToolCall(record)) = thread.transcript.get(row) else {
            return;
        };
        let local = self.store.active_remote_thread.is_none();
        let expanded = record.expanded;
        self.lock_tool_anchor(row);
        if expanded {
            self.transcript
                .tool_pages
                .entry(tool_id.clone())
                .or_default();
            if local && self.core_handle.is_some() && self.store.has_unloaded_payload_blob(&tool_id)
            {
                self.dispatch_core_command(UiCommand::LoadPayloadChunk {
                    thread_id,
                    item_id: tool_id,
                    range: PayloadSliceRange::Bytes {
                        offset: 0,
                        limit: INITIAL_PAYLOAD_CHUNK_BYTES,
                    },
                });
            }
        } else {
            self.transcript.tool_pages.remove(&tool_id);
        }
        cx.notify();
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
            if let Some(thread) = self
                .store
                .active_display_thread()
                .filter(|t| t.id == thread_id)
            {
                self.transcript
                    .remeasure_transcript_item_in_thread(thread, row_idx);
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
        self.cold_start_ignition.interrupt();
        if approved {
            self.button_sweep.trigger(
                crate::theme::motion::BottomEdgeSweepState::approve_key(&interaction_id),
                std::time::Instant::now(),
                cx.reduce_motion(),
            );
        }
        if let Some(remote) = self.store.active_remote_thread()
            && remote.summary.thread_id == thread_id
        {
            let host_id = remote.host_id.clone();
            let sw_id = Some(remote.shared_workspace_id.clone());
            if self.core_handle.is_some() {
                self.dispatch_core_command(UiCommand::ResolveRemoteInteraction {
                    host_id,
                    thread_id,
                    shared_workspace_id: sw_id,
                    interaction_id,
                    action: RemoteInteractionAction::Approval { approved, note },
                });
                cx.notify();
                return;
            }
            let remaining = remote
                .thread
                .pending_interactions
                .iter()
                .filter(|p| p.id != interaction_id)
                .cloned()
                .collect::<Vec<_>>();
            let next_state = if remaining.is_empty() {
                if approved {
                    ThreadRunState::Running {
                        action_summary: "远端审批已通过，继续执行…".into(),
                    }
                } else {
                    ThreadRunState::Idle
                }
            } else {
                ThreadRunState::NeedsAttention
            };
            let res = if approved {
                InteractionResolution::Approved { note }
            } else {
                InteractionResolution::Rejected { note }
            };
            if let Some(idx) = self.store.apply_remote_interaction_resolved(
                &host_id,
                &thread_id,
                &interaction_id,
                Some(res),
                next_state,
                remaining,
            ) {
                self.transcript.remeasure_item(idx);
            }
            cx.notify();
            return;
        }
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
        let remote_target = self
            .store
            .active_remote_thread()
            .filter(|r| r.summary.thread_id == thread_id)
            .map(|r| (r.host_id.clone(), r.shared_workspace_id.clone()));

        let transcript_source = if let Some(remote) = self
            .store
            .active_remote_thread()
            .filter(|r| r.summary.thread_id == thread_id)
        {
            Some(&remote.thread.transcript)
        } else {
            self.store
                .threads
                .iter()
                .find(|t| t.id == thread_id)
                .map(|t| &t.transcript)
        };

        let Some((row_idx, detail)) = transcript_source.and_then(|items| {
            items.iter().enumerate().find_map(|(idx, item)| {
                if let TranscriptItem::Interaction { card, .. } = item
                    && card.id == interaction_id
                    && let InteractionPayload::Question(detail) = &card.payload
                {
                    Some((idx, detail.clone()))
                } else {
                    None
                }
            })
        }) else {
            return;
        };

        if detail.has_structured_prompts() {
            let answers: Vec<QuestionPromptAnswer> = detail
                .prompts
                .iter()
                .enumerate()
                .map(|(pi, prompt)| {
                    let key = question_input_key(&interaction_id, Some(pi));
                    let raw_text = self
                        .question_textareas
                        .get(&key)
                        .map(|ta| ta.read(cx).value().to_string())
                        .or_else(|| {
                            self.question_inputs
                                .get(&key)
                                .map(|inp| inp.read(cx).value().to_string())
                        })
                        .unwrap_or_else(|| prompt.draft_free_text.clone());
                    let free_text = if prompt.allow_free_text && !raw_text.trim().is_empty() {
                        Some(if prompt.multiline {
                            raw_text
                        } else {
                            raw_text.trim().to_string()
                        })
                    } else {
                        None
                    };
                    QuestionPromptAnswer {
                        prompt_id: prompt.id.clone(),
                        selected_options: prompt.selected_option_ids.clone(),
                        free_text,
                    }
                })
                .collect();
            let mut preview = detail.clone();
            let Some(normalized_answers) = preview.validate_and_apply_multi_answers(&answers)
            else {
                return;
            };

            if let Some((host_id, sw_id)) = remote_target {
                if self.core_handle.is_some() {
                    self.dispatch_core_command(UiCommand::ResolveRemoteInteraction {
                        host_id,
                        thread_id,
                        shared_workspace_id: Some(sw_id),
                        interaction_id,
                        action: RemoteInteractionAction::MultiQuestion {
                            answers: normalized_answers,
                            cancel: false,
                        },
                    });
                    cx.notify();
                    return;
                }
                let remaining = self
                    .store
                    .active_remote_thread()
                    .map(|r| {
                        r.thread
                            .pending_interactions
                            .iter()
                            .filter(|p| p.id != interaction_id)
                            .cloned()
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let next_state = if remaining.is_empty() {
                    ThreadRunState::Running {
                        action_summary: "已提交远端回答，继续执行…".into(),
                    }
                } else {
                    ThreadRunState::NeedsAttention
                };
                let res = InteractionResolution::SubmittedMulti {
                    answers: normalized_answers,
                };
                self.remove_question_inputs_for_card(&interaction_id);
                if let Some(idx) = self.store.apply_remote_interaction_resolved(
                    &host_id,
                    &thread_id,
                    &interaction_id,
                    Some(res),
                    next_state,
                    remaining,
                ) {
                    self.transcript.remeasure_item(idx);
                }
                cx.notify();
                return;
            }

            if self.core_handle.is_some() {
                self.dispatch_core_command(UiCommand::ResolveMultiQuestion {
                    thread_id,
                    interaction_id,
                    answers: normalized_answers,
                });
                cx.notify();
                return;
            }

            if self
                .store
                .resolve_multi_question(&thread_id, &interaction_id, normalized_answers)
            {
                self.remove_question_inputs_for_card(&interaction_id);
                if self.store.active_thread_id.as_deref() == Some(thread_id.as_str()) {
                    self.transcript.remeasure_item(row_idx);
                }
                cx.notify();
            }
            return;
        }

        let selected_options = detail.draft_selected;
        let draft_text = detail.draft_free_text;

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

        if let Some((host_id, sw_id)) = remote_target {
            if self.core_handle.is_some() {
                self.dispatch_core_command(UiCommand::ResolveRemoteInteraction {
                    host_id,
                    thread_id,
                    shared_workspace_id: Some(sw_id),
                    interaction_id,
                    action: RemoteInteractionAction::Question {
                        selected_options,
                        free_text: Some(free_text),
                        cancel: false,
                    },
                });
                cx.notify();
                return;
            }
            let remaining = self
                .store
                .active_remote_thread()
                .map(|r| {
                    r.thread
                        .pending_interactions
                        .iter()
                        .filter(|p| p.id != interaction_id)
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let next_state = if remaining.is_empty() {
                ThreadRunState::Running {
                    action_summary: "已提交远端回答，继续执行…".into(),
                }
            } else {
                ThreadRunState::NeedsAttention
            };
            let normalized = (!free_text.trim().is_empty()).then_some(free_text);
            let res = InteractionResolution::Submitted {
                selected_options,
                free_text: normalized,
            };
            self.remove_question_inputs_for_card(&interaction_id);
            if let Some(idx) = self.store.apply_remote_interaction_resolved(
                &host_id,
                &thread_id,
                &interaction_id,
                Some(res),
                next_state,
                remaining,
            ) {
                self.transcript.remeasure_item(idx);
            }
            cx.notify();
            return;
        }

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

        if self.store.resolve_question(
            &thread_id,
            &interaction_id,
            selected_options,
            Some(free_text),
        ) {
            self.remove_question_inputs_for_card(&interaction_id);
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
        if let Some(remote) = self.store.active_remote_thread()
            && remote.summary.thread_id == thread_id
        {
            let host_id = remote.host_id.clone();
            let sw_id = Some(remote.shared_workspace_id.clone());
            if self.core_handle.is_some() {
                self.dispatch_core_command(UiCommand::ResolveRemoteInteraction {
                    host_id,
                    thread_id,
                    shared_workspace_id: sw_id,
                    interaction_id,
                    action: RemoteInteractionAction::Question {
                        selected_options: Vec::new(),
                        free_text: None,
                        cancel: true,
                    },
                });
                cx.notify();
                return;
            }
            let remaining = remote
                .thread
                .pending_interactions
                .iter()
                .filter(|p| p.id != interaction_id)
                .cloned()
                .collect::<Vec<_>>();
            let next_state = if remaining.is_empty() {
                ThreadRunState::Idle
            } else {
                ThreadRunState::NeedsAttention
            };
            self.remove_question_inputs_for_card(&interaction_id);
            if let Some(idx) = self.store.apply_remote_interaction_resolved(
                &host_id,
                &thread_id,
                &interaction_id,
                Some(InteractionResolution::Cancelled),
                next_state,
                remaining,
            ) {
                self.transcript.remeasure_item(idx);
            }
            cx.notify();
            return;
        }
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
            self.remove_question_inputs_for_card(&interaction_id);
            if let Some(idx) = row_idx
                && self.store.active_thread_id.as_deref() == Some(thread_id.as_str())
            {
                self.transcript.remeasure_item(idx);
            }
            cx.notify();
        }
    }

    fn remeasure_active_transcript_item_by_id(&mut self, thread_id: &str, item_id: &str) {
        if self.store.active_thread_id.as_deref() != Some(thread_id) {
            return;
        }
        if let Some(idx) = self
            .store
            .active_display_thread()
            .and_then(|t| t.find_transcript_item_index(item_id))
        {
            self.transcript.remeasure_item(idx);
        }
    }

    /// Enters inline edit mode on a user message bubble inside a local idle `agy` thread (`WO-029`).
    pub fn begin_edit_user_message(
        &mut self,
        thread_id: String,
        item_id: String,
        original_content: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.store.active_remote_thread.is_some()
            || self.store.is_viewing_archived_thread()
            || self.store.is_thread_archived(&thread_id)
            || is_system_watch_wake_message(&original_content)
        {
            return;
        }
        let Some(thread) = self.store.threads.iter().find(|t| t.id == thread_id) else {
            return;
        };
        if thread.harness != HarnessKind::Agy {
            return;
        }
        let is_idle = matches!(
            thread.state,
            ThreadRunState::Idle | ThreadRunState::Completed
        ) && !thread.has_pending_interactions();
        if !is_idle {
            self.show_toast(
                crate::theme::ToastTone::Warning,
                "会话正在运行中，请先停止当前回合再编辑重跑",
                cx,
            );
            return;
        }

        let prev_editing = self.editing_user_message.take();
        self.editing_user_message = Some((thread_id.clone(), item_id.clone()));
        self.editing_user_message_submitting = false;
        self.user_message_edit_textarea.update(cx, |textarea, cx| {
            textarea.set_value(original_content, window, cx);
            textarea.focus(window, cx);
        });
        if let Some((prev_tid, prev_mid)) = prev_editing {
            self.remeasure_active_transcript_item_by_id(&prev_tid, &prev_mid);
        }
        self.remeasure_active_transcript_item_by_id(&thread_id, &item_id);
        cx.notify();
    }

    /// Cancels inline user message editing and restores normal bubble display (`WO-029`).
    pub fn cancel_edit_user_message(&mut self, cx: &mut Context<Self>) {
        let prev = self.editing_user_message.take();
        self.editing_user_message_submitting = false;
        if let Some((tid, mid)) = prev {
            self.remeasure_active_transcript_item_by_id(&tid, &mid);
            cx.notify();
        }
    }

    /// Submits the currently edited user message for native `agy` rollback & rerun (`WO-029`).
    pub fn submit_edit_and_rerun_user_message(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.editing_user_message_submitting {
            return;
        }
        let Some((thread_id, item_id)) = self.editing_user_message.clone() else {
            return;
        };
        let new_content = self
            .user_message_edit_textarea
            .read(cx)
            .value()
            .trim()
            .to_string();
        if new_content.is_empty() {
            return;
        }
        let Some(thread) = self.store.threads.iter().find(|t| t.id == thread_id) else {
            self.cancel_edit_user_message(cx);
            return;
        };
        let is_idle = matches!(
            thread.state,
            ThreadRunState::Idle | ThreadRunState::Completed
        ) && !thread.has_pending_interactions();
        if !is_idle {
            self.show_toast(
                crate::theme::ToastTone::Warning,
                "会话正在运行中，请先停止当前回合再编辑重跑",
                cx,
            );
            return;
        }

        self.editing_user_message_submitting = true;
        self.show_toast(crate::theme::ToastTone::Info, "正在回退并重跑…", cx);
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::EditAndRerunAgyMessage {
                thread_id,
                item_id,
                new_content,
            });
        } else {
            // Local demo/replay fallback when no CoreRuntime is attached.
            self.cancel_edit_user_message(cx);
        }
        cx.notify();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WatchTargetAction {
    InspectApproval {
        host: Option<String>,
        workspace: Option<String>,
        thread: String,
        interaction: String,
    },
    OpenLocalThread {
        thread_id: String,
    },
    OpenRemoteThread {
        host_id: String,
        thread_id: String,
        shared_workspace_id: Option<String>,
    },
    Warn(&'static str),
}

pub(crate) fn resolve_watch_target_action(
    store: &workbench_core::model::WorkbenchStore,
    has_core_handle: bool,
    target: &crate::thread::watch_notice::WatchTarget,
    handle: bool,
) -> WatchTargetAction {
    if handle {
        return match target
            .interaction
            .as_deref()
            .filter(|id| !id.trim().is_empty())
        {
            Some(interaction) => WatchTargetAction::InspectApproval {
                host: target.host.clone(),
                workspace: target.workspace.clone(),
                thread: target.thread.clone(),
                interaction: interaction.to_string(),
            },
            None => WatchTargetAction::Warn("该请求已失效或正在处理，请核对待处理列表"),
        };
    }

    if let Some(host_id) = target.host.as_deref().filter(|h| !h.trim().is_empty()) {
        if target.thread.trim().is_empty()
            || store
                .paired_peers
                .iter()
                .any(|p| p.host_id == host_id && p.revoked)
        {
            return WatchTargetAction::Warn("未找到该远端子会话，可能已被移除或离线");
        }
        if let Some(remote) = store.remote_host_states.get(host_id).and_then(|st| {
            st.threads.iter().find(|t| {
                t.thread_id == target.thread
                    && target
                        .workspace
                        .as_deref()
                        .is_none_or(|w| w == t.shared_workspace_id)
            })
        }) {
            return WatchTargetAction::OpenRemoteThread {
                host_id: host_id.to_string(),
                thread_id: remote.thread_id.clone(),
                shared_workspace_id: target
                    .workspace
                    .clone()
                    .or_else(|| Some(remote.shared_workspace_id.clone())),
            };
        }
        if has_core_handle
            && store
                .paired_peers
                .iter()
                .any(|p| p.host_id == host_id && !p.revoked)
        {
            return WatchTargetAction::OpenRemoteThread {
                host_id: host_id.to_string(),
                thread_id: target.thread.clone(),
                shared_workspace_id: target.workspace.clone(),
            };
        }
        return WatchTargetAction::Warn("未找到该远端子会话，可能已被移除或离线");
    }

    if let Some(thread) = store.threads.iter().find(|t| {
        t.id == target.thread
            && target
                .workspace
                .as_deref()
                .is_none_or(|w| w == t.workspace_id)
    }) {
        WatchTargetAction::OpenLocalThread {
            thread_id: thread.id.clone(),
        }
    } else {
        WatchTargetAction::Warn("未找到该子会话，可能已被归档或移除")
    }
}

#[cfg(all(test, target_os = "windows"))]
#[test]
fn wo040_watch_click_focuses_exact_approval_and_opens_child_in_main() {
    use crate::thread::watch_notice::WatchTarget;
    use workbench_core::model::{PendingInteractionKind, PendingInteractionRef};

    // The Windows headless platform cannot create a Window. Use an invisible
    // window so the click handler runs against the real shell and inspector.
    let (tx, rx) = std::sync::mpsc::channel();
    gpui_platform::application().run(move |cx| {
        gpui_component::init(cx);
        let options = gpui::WindowOptions {
            show: false,
            focus: false,
            ..Default::default()
        };
        let opened = cx.open_window(options, move |window, cx| {
            let shell = cx.new(|cx| {
                WorkbenchShell::new(
                    &Default::default(),
                    &Default::default(),
                    None,
                    None,
                    false,
                    window,
                    cx,
                )
            });
            shell.update(cx, |shell, cx| {
                let mut child = shell.store.active_thread().unwrap().clone();
                let parent_id = child.id.clone();
                child.parent_thread_id = Some(parent_id.clone());
                child.pending_interactions = ["req-1", "req-2"]
                    .map(|id| PendingInteractionRef {
                        id: id.into(),
                        kind: PendingInteractionKind::Approval,
                        summary: "approve".into(),
                    })
                    .into();
                child.id = "child-a".into();
                shell.store.threads.push(child.clone());
                child.id = "child-b".into();
                let mut target = WatchTarget {
                    host: None,
                    workspace: Some(child.workspace_id.clone()),
                    thread: child.id.clone(),
                    interaction: Some("req-2".into()),
                };
                shell.store.threads.push(child);
                shell.open_watch_target(&target, true, window, cx);
                assert!(shell.pending_panel);
                let key = &shell.right_files.panel.selected.as_ref().unwrap().key;
                assert_eq!(key.thread, "child-b");
                assert_eq!(key.interaction, "req-2");
                assert_eq!(shell.store.active_thread_id.as_ref(), Some(&parent_id));

                shell.open_inspector(crate::right_panel::InspectorPage::Library, true, Some(window), cx);
                target.interaction = Some("expired".into());
                shell.open_watch_target(&target, true, window, cx);
                assert!(
                    !shell.pending_panel,
                    "stale requests must not fall back to the first approval"
                );
                assert_eq!(shell.store.active_thread_id.as_ref(), Some(&parent_id));

                shell.open_watch_target(&target, false, window, cx);
                assert_eq!(shell.store.active_thread_id.as_deref(), Some("child-b"));
            });
            cx.new(|_| gpui::Empty)
        });
        cx.spawn(async move |cx| {
            let result = opened.await;
            tx.send(result.is_ok()).unwrap();
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
    assert_eq!(rx.try_recv(), Ok(true));
}

pub(crate) fn should_auto_load_earlier_on_scroll(
    delta_y_px: f32,
    at_top_boundary: bool,
    has_more_history: bool,
    already_loading: bool,
) -> bool {
    delta_y_px > 0.0 && at_top_boundary && has_more_history && !already_loading
}

pub(crate) fn should_auto_load_newer_on_scroll(
    delta_y_px: f32,
    at_bottom_boundary: bool,
    has_newer_history: bool,
    already_loading: bool,
) -> bool {
    delta_y_px < -0.5 && at_bottom_boundary && has_newer_history && !already_loading
}

#[cfg(test)]
#[test]
fn scroll_up_at_top_boundary_auto_loads_earlier_history_only_when_eligible() {
    assert!(should_auto_load_earlier_on_scroll(24.0, true, true, false));
    assert!(
        !should_auto_load_earlier_on_scroll(0.0, true, true, false),
        "zero delta must not trigger"
    );
    assert!(
        !should_auto_load_earlier_on_scroll(-24.0, true, true, false),
        "downward scroll must not trigger"
    );
    assert!(
        !should_auto_load_earlier_on_scroll(24.0, false, true, false),
        "scroll away from top boundary must not trigger"
    );
    assert!(
        !should_auto_load_earlier_on_scroll(24.0, true, false, false),
        "must not trigger when no older history exists"
    );
    assert!(
        !should_auto_load_earlier_on_scroll(24.0, true, true, true),
        "must guard against duplicate concurrent older-page loads"
    );
}

#[cfg(test)]
#[test]
fn wo_115_scroll_down_at_bottom_boundary_auto_loads_newer_history_only_when_eligible() {
    assert!(should_auto_load_newer_on_scroll(-24.0, true, true, false));
    assert!(!should_auto_load_newer_on_scroll(-0.5, true, true, false));
    assert!(!should_auto_load_newer_on_scroll(0.0, true, true, false));
    assert!(!should_auto_load_newer_on_scroll(24.0, true, true, false));
    assert!(!should_auto_load_newer_on_scroll(-24.0, false, true, false));
    assert!(!should_auto_load_newer_on_scroll(-24.0, true, false, false));
    assert!(!should_auto_load_newer_on_scroll(-24.0, true, true, true));
}
