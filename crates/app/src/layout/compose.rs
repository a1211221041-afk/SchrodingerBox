use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui::{
    ClipboardEntry, ClipboardItem, Context, Focusable as _, ImageFormat, KeyDownEvent, Window,
};
use gpui_component::input::{Backspace, Enter, Escape, IndentInline, MoveDown, MoveUp};
use workbench_core::command::UiCommand;
use workbench_core::model::{
    DEFAULT_MANUAL_EXCERPT_MAX_BYTES, DEFAULT_MAX_WORKSPACE_SCAN_FILES, DraftAnnotation,
    DraftPayload, FilePathAttachment, HarnessKind, ImageAttachment, MentionKeyAction,
    MentionMenuItem, SlashKeyAction, SlashMenuItem, SlashPromptTemplate, SlashSkillEntry,
    SubmitOrigin, ThinkingLevel, ThreadReference, ThreadReferenceExcerpt, ThreadRunState,
    ThreadSummary, TranscriptItem, WorkbenchStore, append_excerpt_to_draft_text,
    compose_prompt_with_file_paths, decide_mention_key_action, decide_slash_key_action,
    detect_mention_trigger, detect_slash_trigger, format_file_mention_token,
    format_manual_thread_excerpt_block, ingest_image_bytes, is_supported_image_file_extension,
    parse_slash_template_markdown, remove_mention_trigger, replace_mention_trigger,
    scan_installed_skills, scan_workspace_files,
};
use workbench_core::store::{truncate_utf8_bytes, unix_epoch_ms};

use crate::composer::mention::MentionMenuOverlayState;
use crate::composer::slash::{
    ConfirmedSlashCommand, ConfirmedSlashKind, SlashMenuOverlayState, strip_slash_trigger_for_chip,
};
use crate::composer::{
    ComposerExecutionPlanState, ComposerPlanExpansionState, ComposerPopupMenu, UsagePopoverKind,
    ComposerQueuedMessagesState, QueuedMessagePreview, build_composer_placeholder,
    format_queued_message_preview,
};
use crate::thread::annotations::{blocked_diff_target, has_stale_annotations};

use super::WorkbenchShell;
use super::view::{
    GlobalShellShortcut, GlobalShortcutDecision, ShellShortcutGuard, decide_global_shell_shortcut,
};

pub(super) const SUBMIT_GUARD_TIMEOUT: Duration = Duration::from_secs(30);
const DRAFT_SAVE_DEBOUNCE: Duration = Duration::from_millis(250);
pub(super) const QUEUED_SUBMIT_ORIGIN_PREFIX: &str = "queued::";
pub(super) const REMOTE_LOCAL_PATH_BLOCKED_MSG: &str = "远端会话不支持直接附加本机绝对路径";

/// Composes user text with optional local file path attachments.
///
/// P0 security ban (`WO-119C-1`): when targeting a remote host thread or remote new-thread draft,
/// NEVER auto-concatenates controller-local absolute paths into outbound prompt text.
pub(super) fn compose_prompt_for_target(
    is_remote: bool,
    text: &str,
    files: &[FilePathAttachment],
) -> Result<String, &'static str> {
    if is_remote {
        if !files.is_empty() {
            return Err(REMOTE_LOCAL_PATH_BLOCKED_MSG);
        }
        Ok(text.to_string())
    } else {
        Ok(compose_prompt_with_file_paths(text, files))
    }
}

/// Returns `true` when `origin` belongs to an out-of-band queued-message dispatch (single-item
/// steer, steer-all, or auto-dequeue) whose receipt must NOT wipe the live composer draft (`WO-014`).
pub(super) fn is_queued_submit_origin(origin: &SubmitOrigin) -> bool {
    origin
        .user_draft_key_and_version()
        .is_some_and(|(key, _)| key.starts_with(QUEUED_SUBMIT_ORIGIN_PREFIX))
}

/// Submission routing mode for `WorkbenchShell::send_or_queue` (`WO-134`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ComposerSubmitMode {
    /// Plain `Enter` / primary Send button: enqueue when active thread is running, else direct send.
    Default,
    /// `Ctrl+Enter` (`Cmd+Enter` on macOS): bypass running queue and send/steer draft directly.
    BypassQueueDirectSend,
    /// Explicit "加入排队" menu action: always enqueue onto the active thread's queue.
    ForceQueue,
}

/// Pure routing decision for `Ctrl+Enter` (`Cmd+Enter` on macOS) secondary submit (`WO-134`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SecondaryEnterAction {
    /// Bypass running queue and immediately send/steer the current composer draft.
    DirectSendDraft,
    /// Composer draft is empty while queued items exist: preserve legacy steer-all-queued behavior.
    SendAllQueued,
    /// Neither draft nor queued messages are present.
    Noop,
}

/// Returns `true` when the active composer draft carries any submittable payload, including
/// annotation-only drafts with empty prose (`WO-134`).
pub(super) fn has_submittable_draft_content(
    text: &str,
    annotations: &[DraftAnnotation],
    images: &[ImageAttachment],
    files: &[FilePathAttachment],
    has_confirmed_slash: bool,
) -> bool {
    !text.trim().is_empty()
        || !annotations.is_empty()
        || !images.is_empty()
        || !files.is_empty()
        || has_confirmed_slash
}

/// Decides what `Ctrl+Enter` (`Cmd+Enter` on macOS) should trigger (`WO-134`):
/// - Any submittable draft (including annotation-only) bypasses the queue and sends directly.
/// - An empty draft with queued messages preserves legacy steer-all-queued behavior.
pub(super) const fn decide_secondary_enter_action(
    has_submittable_draft: bool,
    has_queued_messages: bool,
) -> SecondaryEnterAction {
    if has_submittable_draft {
        SecondaryEnterAction::DirectSendDraft
    } else if has_queued_messages {
        SecondaryEnterAction::SendAllQueued
    } else {
        SecondaryEnterAction::Noop
    }
}

/// Pure gate deciding whether `send_or_queue` should enqueue into the running queue or send
/// directly (`WO-014` / `WO-134`).
pub(super) const fn should_enqueue_submission(
    mode: ComposerSubmitMode,
    is_active_thread_running: bool,
) -> bool {
    match mode {
        ComposerSubmitMode::Default => is_active_thread_running,
        ComposerSubmitMode::BypassQueueDirectSend => false,
        ComposerSubmitMode::ForceQueue => true,
    }
}

/// Returns `true` when a local thread is actively executing a foreground turn and plain `Enter` /
/// Send clicks should enqueue into the per-thread queue instead of steering directly (`WO-014`).
pub(super) fn is_thread_running_for_queue(thread: &ThreadSummary) -> bool {
    let is_agy_bg_listening_only = thread.harness == HarnessKind::Agy
        && !thread.has_pending_interactions()
        && thread
            .state
            .running_summary()
            .is_some_and(|s| s.starts_with("后台监听中"));
    thread.state.is_running() && !is_agy_bg_listening_only
}

/// Pure gate deciding whether a thread state transition should automatically pop and send the next
/// FIFO queued message (`WO-014`).
///
/// Strictly triggers ONLY when transitioning out of an active running turn into
/// [`ThreadRunState::Completed`] on a non-archived, non-disconnected thread with no pending
/// interactions. Manual cancellation/stop (`Idle`), error/failure (`Idle`), or `NeedsAttention`
/// ALWAYS preserve the remaining queue untouched.
pub(super) fn should_auto_dequeue_after_state_transition(
    prev_was_running: bool,
    next_state: &ThreadRunState,
    has_queued: bool,
    is_archived: bool,
    has_pending_interactions: bool,
    has_disconnect_banner: bool,
) -> bool {
    prev_was_running
        && matches!(next_state, ThreadRunState::Completed)
        && has_queued
        && !is_archived
        && !has_pending_interactions
        && !has_disconnect_banner
}

/// Lossless queued message payload stored per thread in FIFO order (`WO-014`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct QueuedMessage {
    pub id: u64,
    /// Raw textarea text prior to slash command composition so Edit restores exact input.
    pub text: String,
    pub references: Vec<ThreadReference>,
    pub annotations: Vec<DraftAnnotation>,
    pub images: Vec<ImageAttachment>,
    pub files: Vec<FilePathAttachment>,
    pub confirmed_slash: Option<ConfirmedSlashCommand>,
}

impl QueuedMessage {
    pub(super) fn is_empty(&self) -> bool {
        self.text.trim().is_empty()
            && self.annotations.is_empty()
            && self.images.is_empty()
            && self.files.is_empty()
            && self.confirmed_slash.is_none()
    }

    pub(super) fn to_preview(&self) -> QueuedMessagePreview {
        let mut summary = format_queued_message_preview(
            &self.text,
            self.confirmed_slash.as_ref(),
            self.images.len(),
            self.references.len(),
            self.annotations.len(),
        );
        if !self.files.is_empty() && self.text.trim().is_empty() && self.confirmed_slash.is_none() {
            let file_part = if self.files.len() == 1 {
                self.files[0].display_name()
            } else {
                format!("{} 个文件", self.files.len())
            };
            if summary == "排队消息" {
                summary = file_part;
            } else {
                summary = format!("{summary} · {file_part}");
            }
        }
        QueuedMessagePreview {
            id: self.id,
            summary,
            image_count: self.images.len(),
            reference_count: self.references.len(),
            annotation_count: self.annotations.len(),
        }
    }
}

/// Final resolved submission payload produced from one or more [`QueuedMessage`] entries (`WO-014`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ResolvedQueuedSubmission {
    pub content: String,
    pub references: Vec<ThreadReference>,
    pub annotations: Vec<DraftAnnotation>,
    pub images: Vec<ImageAttachment>,
}

/// Merges one or more queued messages (in FIFO order) into a single harness-formatted submission
/// payload for either a local (`is_remote == false`) or remote (`is_remote == true`) target.
///
/// When `is_remote == true`, rejects any queued message carrying controller-local file path
/// attachments (`WO-119C-1` P0 security ban) instead of auto-concatenating local absolute paths.
pub(super) fn merge_queued_messages_for_target(
    items: &[QueuedMessage],
    harness: HarnessKind,
    is_remote: bool,
) -> Result<Option<ResolvedQueuedSubmission>, &'static str> {
    if is_remote && items.iter().any(|item| !item.files.is_empty()) {
        return Err(REMOTE_LOCAL_PATH_BLOCKED_MSG);
    }
    let mut text_parts: Vec<String> = Vec::new();
    let mut references: Vec<ThreadReference> = Vec::new();
    let mut annotations: Vec<DraftAnnotation> = Vec::new();
    let mut images: Vec<ImageAttachment> = Vec::new();

    for item in items {
        let composed = match item.confirmed_slash {
            Some(ref chip) => chip.compose_submit_text_for_harness(harness, &item.text),
            None => item.text.clone(),
        };
        let composed = if is_remote {
            composed
        } else {
            compose_prompt_with_file_paths(&composed, &item.files)
        };
        let trimmed = composed.trim();
        if !trimmed.is_empty() {
            text_parts.push(trimmed.to_string());
        }
        for r in &item.references {
            if !references
                .iter()
                .any(|existing| existing.matches_same_thread(r))
            {
                references.push(r.clone());
            }
        }
        annotations.extend(item.annotations.iter().cloned());
        images.extend(item.images.iter().cloned());
    }

    let content = text_parts.join("\n\n");
    if content.trim().is_empty() && annotations.is_empty() && images.is_empty() {
        return Ok(None);
    }
    Ok(Some(ResolvedQueuedSubmission {
        content,
        references,
        annotations,
        images,
    }))
}

/// Merges one or more queued messages (in FIFO order) into a single local harness-formatted
/// submission payload (`WO-014`).
pub(super) fn merge_queued_messages_for_steer(
    items: &[QueuedMessage],
    harness: HarnessKind,
) -> Option<ResolvedQueuedSubmission> {
    merge_queued_messages_for_target(items, harness, false)
        .ok()
        .flatten()
}

const STALE_NOTICE: &str = "批注已过期，请先对照原文并重绑或移除";

fn stale_excerpt(ann: &DraftAnnotation, text: &str, exact: bool) -> bool {
    let Some(source) = text.get(ann.primary_range()) else {
        return true;
    };
    if source.is_empty() {
        return true;
    }
    // TextView select-all spans the generated fence, but quotes only its body.
    // Partial selections already use offsets in the fenced source.
    if exact
        && source.len() == text.len()
        && source.starts_with("```")
        && let Some((_, rest)) = source.split_once('\n')
        && let Some((body, _)) = rest.rsplit_once('\n')
    {
        return body.trim() != ann.quote.trim();
    }
    exact && source.trim() != ann.quote.trim()
}

type EditorSelections = Vec<(std::ops::Range<usize>, bool)>;

/// Per-thread isolated FIFO message queue for running sessions (`WO-014`).
#[derive(Debug, Clone, Default)]
pub(super) struct ThreadMessageQueueState {
    next_id: u64,
    queues: BTreeMap<String, VecDeque<QueuedMessage>>,
    editor_owner: Option<String>,
    selections: BTreeMap<String, EditorSelections>,
}

impl ThreadMessageQueueState {
    // The live editor owns its selection. Only inactive threads need a saved copy.
    fn switch_editor(
        &mut self,
        key: String,
        current: EditorSelections,
    ) -> Option<EditorSelections> {
        if self.editor_owner.as_ref() == Some(&key) {
            return None;
        }
        let restore = self.selections.remove(&key).unwrap_or_default();
        if let Some(previous) = self.editor_owner.replace(key) {
            self.selections.insert(previous, current);
        }
        Some(restore)
    }

    #[allow(dead_code)]
    pub(super) fn enqueue(
        &mut self,
        thread_key: &str,
        text: String,
        references: Vec<ThreadReference>,
        annotations: Vec<DraftAnnotation>,
        images: Vec<ImageAttachment>,
        confirmed_slash: Option<ConfirmedSlashCommand>,
    ) -> Option<QueuedMessage> {
        self.enqueue_with_files(
            thread_key,
            text,
            references,
            annotations,
            images,
            Vec::new(),
            confirmed_slash,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn enqueue_with_files(
        &mut self,
        thread_key: &str,
        text: String,
        references: Vec<ThreadReference>,
        annotations: Vec<DraftAnnotation>,
        images: Vec<ImageAttachment>,
        files: Vec<FilePathAttachment>,
        confirmed_slash: Option<ConfirmedSlashCommand>,
    ) -> Option<QueuedMessage> {
        if thread_key.trim().is_empty() {
            return None;
        }
        let candidate = QueuedMessage {
            id: 0,
            text,
            references,
            annotations,
            images,
            files,
            confirmed_slash,
        };
        if candidate.is_empty() {
            return None;
        }
        self.next_id = self.next_id.saturating_add(1);
        let msg = QueuedMessage {
            id: self.next_id,
            ..candidate
        };
        self.queues
            .entry(thread_key.to_string())
            .or_default()
            .push_back(msg.clone());
        Some(msg)
    }

    pub(super) fn pop_front(&mut self, thread_key: &str) -> Option<QueuedMessage> {
        let popped = self.queues.get_mut(thread_key)?.pop_front();
        if self.queues.get(thread_key).is_some_and(VecDeque::is_empty) {
            self.queues.remove(thread_key);
        }
        popped
    }

    pub(super) fn push_front(&mut self, thread_key: &str, msg: QueuedMessage) {
        if thread_key.trim().is_empty() {
            return;
        }
        self.queues
            .entry(thread_key.to_string())
            .or_default()
            .push_front(msg);
    }

    pub(super) fn remove_by_id(&mut self, thread_key: &str, id: u64) -> Option<QueuedMessage> {
        let queue = self.queues.get_mut(thread_key)?;
        let pos = queue.iter().position(|m| m.id == id)?;
        let removed = queue.remove(pos);
        if queue.is_empty() {
            self.queues.remove(thread_key);
        }
        removed
    }

    pub(super) fn take_all(&mut self, thread_key: &str) -> Vec<QueuedMessage> {
        self.queues
            .remove(thread_key)
            .map(|q| q.into_iter().collect())
            .unwrap_or_default()
    }

    pub(super) fn restore_front_batch(&mut self, thread_key: &str, items: Vec<QueuedMessage>) {
        if thread_key.trim().is_empty() || items.is_empty() {
            return;
        }
        let queue = self.queues.entry(thread_key.to_string()).or_default();
        for item in items.into_iter().rev() {
            queue.push_front(item);
        }
    }

    pub(super) fn clear_threads(&mut self, thread_ids: &[String]) {
        for tid in thread_ids {
            self.queues.remove(tid);
            self.selections.remove(tid);
        }
    }

    pub(super) fn clear_remote_host(&mut self, host_id: &str) {
        let prefix = format!("remote::{}::", host_id.trim());
        self.queues.retain(|k, _| !k.starts_with(&prefix));
        self.selections.retain(|k, _| !k.starts_with(&prefix));
    }

    pub(super) fn rekey_thread(&mut self, old_key: &str, new_key: &str) {
        if old_key == new_key {
            return;
        }
        if self.editor_owner.as_deref() == Some(old_key) {
            self.editor_owner = Some(new_key.to_string());
        }
        if let Some(saved) = self.selections.remove(old_key) {
            self.selections.insert(new_key.to_string(), saved);
        }
        if let Some(items) = self.queues.remove(old_key) {
            let target = self.queues.entry(new_key.to_string()).or_default();
            for item in items {
                target.push_back(item);
            }
        }
    }

    pub(super) fn len_for(&self, thread_key: &str) -> usize {
        self.queues.get(thread_key).map_or(0, VecDeque::len)
    }

    pub(super) fn is_empty_for(&self, thread_key: &str) -> bool {
        self.len_for(thread_key) == 0
    }

    #[cfg(test)]
    pub(super) fn items_for(&self, thread_key: &str) -> Vec<&QueuedMessage> {
        self.queues
            .get(thread_key)
            .map(|q| q.iter().collect())
            .unwrap_or_default()
    }

    pub(super) fn previews_for(&self, thread_key: &str) -> Vec<QueuedMessagePreview> {
        self.queues
            .get(thread_key)
            .map(|q| {
                q.iter()
                    .map(|msg| {
                        let mut preview = msg.to_preview();
                        if msg
                            .annotations
                            .iter()
                            .any(|ann| blocked_diff_target(ann, Some(thread_key)))
                        {
                            preview.summary.insert_str(0, "批注已过期 · ");
                        }
                        preview
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Captures the active thread draft (text, references, annotations, images, confirmed slash chip),
/// enqueues it onto `queue` under `thread_key`, and clears the live draft cleanly (`WO-014`).
pub(super) fn enqueue_draft_into_queue(
    store: &mut WorkbenchStore,
    confirmed_slash_commands: &mut BTreeMap<Option<String>, ConfirmedSlashCommand>,
    queue: &mut ThreadMessageQueueState,
    thread_key: &str,
    textarea_text: String,
) -> Option<(QueuedMessage, DraftPayload)> {
    if store.active_composer_draft_key().as_deref() != Some(thread_key) {
        return None;
    }
    let draft_payload = store.draft_payload_for(Some(thread_key));
    if draft_payload
        .annotations
        .iter()
        .any(|ann| blocked_diff_target(ann, Some(thread_key)))
        || has_stale_annotations(&draft_payload.annotations)
    {
        return None;
    }
    let confirmed_slash = confirmed_slash_commands
        .get(&Some(thread_key.to_string()))
        .cloned();
    let queued = queue.enqueue_with_files(
        thread_key,
        textarea_text,
        draft_payload.references,
        draft_payload.annotations,
        draft_payload.images,
        draft_payload.files,
        confirmed_slash,
    )?;
    let ver = store.draft_version_for(Some(thread_key));
    let _ = store.clear_draft_if_version_matches(Some(thread_key), ver);
    confirmed_slash_commands.remove(&Some(thread_key.to_string()));
    let cleared_payload = store.draft_payload_for(Some(thread_key));
    Some((queued, cleared_payload))
}

/// Restores an edited [`QueuedMessage`] back into `store`'s draft and `confirmed_slash_commands`
/// with a bumped `draft_version` (`WO-014`).
pub(super) fn restore_queued_message_to_store_draft(
    store: &mut WorkbenchStore,
    confirmed_slash_commands: &mut BTreeMap<Option<String>, ConfirmedSlashCommand>,
    thread_key: &str,
    item: QueuedMessage,
) -> DraftPayload {
    let next_ver = store.draft_version_for(Some(thread_key)).saturating_add(1);
    let restored_payload = DraftPayload {
        draft_key: DraftPayload::draft_key_for(Some(thread_key)),
        text: item.text,
        references: item.references,
        annotations: item.annotations,
        images: item.images,
        files: item.files,
        version: next_ver,
    };
    store.hydrate_draft_from_db(Some(thread_key), Some(restored_payload.clone()));
    if let Some(chip) = item.confirmed_slash {
        confirmed_slash_commands.insert(Some(thread_key.to_string()), chip);
    } else {
        confirmed_slash_commands.remove(&Some(thread_key.to_string()));
    }
    restored_payload
}

/// Appends a resolved queued/steered message directly to `thread_id` in demo / in-memory mode
/// without disturbing the user's live composer draft (`WO-014`).
pub(super) fn apply_queued_message_to_store_in_memory(
    store: &mut WorkbenchStore,
    thread_id: &str,
    resolved: ResolvedQueuedSubmission,
) -> Option<usize> {
    if store.is_thread_archived(thread_id) {
        return None;
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    let ts = workbench_core::store::format_transcript_timestamp_label(now_ms, now_ms);
    let thread = store.threads.iter_mut().find(|t| t.id == thread_id)?;
    let msg_id = format!("{}-msg-{}", thread.id, thread.transcript.len() + 1);
    thread.transcript.push(TranscriptItem::user_with_media(
        msg_id,
        resolved.content,
        ts,
        resolved.references,
        resolved.annotations,
        resolved.images,
    ));
    thread.total_transcript_items = thread.total_transcript_items.max(thread.transcript.len());
    thread.updated_label = "刚刚".into();
    if matches!(
        thread.state,
        ThreadRunState::Idle | ThreadRunState::Completed
    ) {
        thread.state = ThreadRunState::Running {
            action_summary: "已发送，等待 Harness 响应…".into(),
        };
        thread.turn_metrics.elapsed_secs = Some(0);
    }
    thread.transcript.len().checked_sub(1)
}

#[derive(Debug, Clone)]
pub(super) struct OptimisticRollbackPayload {
    pub temp_thread_id: String,
    pub saved_workspace_id: String,
    pub saved_draft_text: String,
    pub saved_draft_references: Vec<ThreadReference>,
    pub saved_draft_annotations: Vec<DraftAnnotation>,
    pub saved_draft_images: Vec<ImageAttachment>,
    pub saved_draft_files: Vec<FilePathAttachment>,
    pub saved_confirmed_slash: Option<ConfirmedSlashCommand>,
}

/// Computes the canonical `ContextualError::scope` key for a local thread or workspace empty draft
/// (`005` / F3) so errors stay attached strictly to their originating session/workspace.
pub(super) fn contextual_error_scope_for(thread_id: Option<&str>, workspace_id: &str) -> String {
    match thread_id {
        Some(tid) if !tid.is_empty() => tid.to_string(),
        _ if !workspace_id.is_empty() => format!("__draft__:{workspace_id}"),
        _ => "__draft__".to_string(),
    }
}

/// Computes the canonical `ContextualError::scope` key for a remote thread (`005` / F3),
/// carrying both `host_id` and `thread_id` so two hosts with colliding thread IDs stay isolated.
pub(super) fn remote_contextual_error_scope(host_id: &str, thread_id: &str) -> String {
    format!("remote::{host_id}::{thread_id}")
}

/// Computes the canonical `ContextualError::scope` key for a remote new-thread draft (`WO-119C-1`).
pub(super) fn remote_new_contextual_error_scope(
    host_id: &str,
    shared_workspace_id: &str,
) -> String {
    format!("remote_new::{host_id}::{shared_workspace_id}")
}

/// Extracts `(host_id, target_id)` from remote prompt/create error operations such as
/// `SendRemoteThreadPrompt(host_id/thread_id)`, `SendRemoteAnnotatedPrompt(host_id/thread_id)`,
/// or `CreateRemoteThread(host_id/shared_workspace_id)` and returns its canonical scope (`005` / F3).
pub(super) fn parse_remote_submit_error_scope(operation: &str) -> Option<String> {
    if let Some(inner) = operation
        .strip_prefix("CreateRemoteThread(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let (host_id, sw_id) = inner.split_once('/')?;
        if !host_id.is_empty() && !sw_id.is_empty() {
            return Some(remote_new_contextual_error_scope(host_id, sw_id));
        }
        return None;
    }
    let inner = operation
        .strip_prefix("SendRemoteThreadPrompt(")
        .or_else(|| operation.strip_prefix("SendRemoteAnnotatedPrompt("))?
        .strip_suffix(')')?;
    let (host_id, thread_id) = inner.split_once('/')?;
    if host_id.is_empty() || thread_id.is_empty() {
        return None;
    }
    Some(remote_contextual_error_scope(host_id, thread_id))
}

/// Pure predicate deciding whether manual queue steer / send-all is blocked because the active
/// thread is awaiting an approval/question (`NeedsAttention` or pending interactions) (`005` / D1).
pub(super) fn is_queue_dispatch_blocked_by_attention(
    has_pending_interactions: bool,
    state: &ThreadRunState,
) -> bool {
    has_pending_interactions || matches!(state, ThreadRunState::NeedsAttention)
}

impl PendingSubmitKind {
    pub(super) fn origin_scope(&self) -> String {
        match self {
            Self::OptimisticNewLocal {
                saved_workspace_id, ..
            } => contextual_error_scope_for(None, saved_workspace_id),
            Self::ExistingLocal { thread_id } => thread_id.clone(),
            Self::Remote {
                host_id, thread_id, ..
            } => remote_contextual_error_scope(host_id, thread_id),
            Self::RemoteNew {
                host_id,
                shared_workspace_id,
                ..
            } => remote_new_contextual_error_scope(host_id, shared_workspace_id),
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct SubmitCoreErrorMatch {
    pub origin_scope: String,
    pub rollback: Option<OptimisticRollbackPayload>,
}

/// Active submission kind protected by [`SubmitGuardState`] (`WO-033`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PendingSubmitKind {
    OptimisticNewLocal {
        temp_thread_id: String,
        saved_workspace_id: String,
        saved_draft_text: String,
        saved_draft_references: Vec<ThreadReference>,
        saved_draft_annotations: Vec<DraftAnnotation>,
        saved_draft_images: Vec<ImageAttachment>,
        saved_draft_files: Vec<FilePathAttachment>,
        saved_confirmed_slash: Option<ConfirmedSlashCommand>,
    },
    ExistingLocal {
        thread_id: String,
    },
    Remote {
        host_id: String,
        thread_id: String,
        draft_key: String,
    },
    RemoteNew {
        host_id: String,
        shared_workspace_id: String,
        draft_key: String,
    },
}

#[derive(Debug, Clone)]
pub(super) struct PendingSubmitGuard {
    id: u64,
    kind: PendingSubmitKind,
    started_at: Instant,
}

/// Re-entrancy lock for composer submissions (empty-state optimistic new thread, existing local
/// thread follow-up, and remote thread prompt) (`WO-033`).
#[derive(Debug, Clone, Default)]
pub(super) struct SubmitGuardState {
    next_id: u64,
    active: Option<PendingSubmitGuard>,
}

impl SubmitGuardState {
    pub(super) fn is_submitting(&self) -> bool {
        self.active.is_some()
    }

    pub(super) fn try_begin(&mut self, kind: PendingSubmitKind, now: Instant) -> Option<u64> {
        if self.active.is_some() {
            return None;
        }
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        self.active = Some(PendingSubmitGuard {
            id,
            kind,
            started_at: now,
        });
        Some(id)
    }

    pub(super) fn clear_if_id(&mut self, id: u64) -> Option<PendingSubmitGuard> {
        if self.active.as_ref().is_some_and(|g| g.id == id) {
            self.active.take()
        } else {
            None
        }
    }

    pub(super) fn cancel_active(&mut self) -> Option<PendingSubmitGuard> {
        self.active.take()
    }

    /// Handles a `CoreEvent::PromptSubmitted` receipt.
    ///
    /// Strictly ignores background origins (`Delegation` / `WatchWake`): they NEVER unlock the
    /// user's submit guard or claim the user's optimistic placeholder thread.
    /// Returns `Some(temp_thread_id)` when a user-created thread matches an in-flight optimistic
    /// placeholder that must be replaced in place.
    pub(super) fn on_prompt_submitted(
        &mut self,
        origin: &SubmitOrigin,
        target_thread_id: &str,
        created_new_thread: bool,
    ) -> Option<String> {
        if !origin.is_user() {
            return None;
        }
        let guard = self.active.as_ref()?;
        match &guard.kind {
            PendingSubmitKind::OptimisticNewLocal { temp_thread_id, .. } if created_new_thread => {
                let Some(PendingSubmitGuard {
                    kind: PendingSubmitKind::OptimisticNewLocal { temp_thread_id, .. },
                    ..
                }) = self.active.take()
                else {
                    return None;
                };
                Some(temp_thread_id)
            }
            PendingSubmitKind::ExistingLocal { thread_id }
                if !created_new_thread && thread_id == target_thread_id =>
            {
                self.active = None;
                None
            }
            _ => None,
        }
    }

    pub(super) fn on_remote_prompt_submitted(
        &mut self,
        host_id: &str,
        thread_id: &str,
        draft_key: &str,
    ) -> bool {
        let matches = matches!(
            &self.active,
            Some(PendingSubmitGuard {
                kind: PendingSubmitKind::Remote {
                    host_id: ph,
                    thread_id: pt,
                    draft_key: pk,
                },
                ..
            }) if (ph == host_id && pt == thread_id) || pk == draft_key
        );
        if matches {
            self.active = None;
        }
        matches
    }

    pub(super) fn on_remote_thread_opened(
        &mut self,
        host_id: &str,
        shared_workspace_id: &str,
    ) -> Option<String> {
        let matches = matches!(
            &self.active,
            Some(PendingSubmitGuard {
                kind: PendingSubmitKind::RemoteNew {
                    host_id: ph,
                    shared_workspace_id: psw,
                    ..
                },
                ..
            }) if ph == host_id && psw == shared_workspace_id
        );
        if matches {
            let guard = self.active.take()?;
            if let PendingSubmitKind::RemoteNew { draft_key, .. } = guard.kind {
                return Some(draft_key);
            }
        }
        None
    }

    /// Handles a `CoreEvent::Error` receipt and returns both the originating submission scope
    /// (for scoped `ContextualError` attribution) and any optimistic rollback payload (`005` / F3).
    pub(super) fn on_core_error_with_scope(
        &mut self,
        operation: &str,
    ) -> Option<SubmitCoreErrorMatch> {
        let guard = self.active.as_ref()?;
        match (&guard.kind, operation) {
            (PendingSubmitKind::OptimisticNewLocal { .. }, "SubmitPrompt" | "SubmitMediaPrompt") => {
                let Some(PendingSubmitGuard { kind, .. }) = self.active.take() else {
                    return None;
                };
                let origin_scope = kind.origin_scope();
                let PendingSubmitKind::OptimisticNewLocal {
                    temp_thread_id,
                    saved_workspace_id,
                    saved_draft_text,
                    saved_draft_references,
                    saved_draft_annotations,
                    saved_draft_images,
                    saved_draft_files,
                    saved_confirmed_slash,
                } = kind
                else {
                    return None;
                };
                Some(SubmitCoreErrorMatch {
                    origin_scope,
                    rollback: Some(OptimisticRollbackPayload {
                        temp_thread_id,
                        saved_workspace_id,
                        saved_draft_text,
                        saved_draft_references,
                        saved_draft_annotations,
                        saved_draft_images,
                        saved_draft_files,
                        saved_confirmed_slash,
                    }),
                })
            }
            (PendingSubmitKind::ExistingLocal { .. }, "SubmitPrompt" | "SubmitMediaPrompt") => {
                let origin_scope = self.active.take()?.kind.origin_scope();
                Some(SubmitCoreErrorMatch {
                    origin_scope,
                    rollback: None,
                })
            }
            (
                PendingSubmitKind::Remote {
                    host_id, thread_id, ..
                },
                op,
            ) if op.starts_with("SendRemoteThreadPrompt")
                || op.starts_with("SendRemoteAnnotatedPrompt") =>
            {
                let expected = remote_contextual_error_scope(host_id, thread_id);
                if let Some(parsed) = parse_remote_submit_error_scope(op)
                    && parsed != expected
                {
                    return None;
                }
                let origin_scope = self.active.take()?.kind.origin_scope();
                Some(SubmitCoreErrorMatch {
                    origin_scope,
                    rollback: None,
                })
            }
            (
                PendingSubmitKind::RemoteNew {
                    host_id,
                    shared_workspace_id,
                    ..
                },
                op,
            ) if op.starts_with("CreateRemoteThread") => {
                let expected = remote_new_contextual_error_scope(host_id, shared_workspace_id);
                if let Some(parsed) = parse_remote_submit_error_scope(op)
                    && parsed != expected
                {
                    return None;
                }
                let origin_scope = self.active.take()?.kind.origin_scope();
                Some(SubmitCoreErrorMatch {
                    origin_scope,
                    rollback: None,
                })
            }
            _ => None,
        }
    }

    /// Handles a `CoreEvent::Error` receipt.
    ///
    /// Returns `Some(OptimisticRollbackPayload)` when an optimistic new-thread submission failed
    /// and must be rolled back.
    #[allow(dead_code)]
    pub(super) fn on_core_error(&mut self, operation: &str) -> Option<OptimisticRollbackPayload> {
        self.on_core_error_with_scope(operation)
            .and_then(|m| m.rollback)
    }

    pub(super) fn expire_if_timed_out(
        &mut self,
        now: Instant,
        timeout: Duration,
    ) -> Option<PendingSubmitGuard> {
        if self
            .active
            .as_ref()
            .is_some_and(|g| now.saturating_duration_since(g.started_at) >= timeout)
        {
            self.active.take()
        } else {
            None
        }
    }
}

/// Builds a stable candidate key for `@` mention items so async insertions never shift selection (`005` / D4).
pub(crate) fn mention_item_key(item: &MentionMenuItem) -> String {
    match item {
        MentionMenuItem::File { relative_path } => format!("file:{relative_path}"),
        MentionMenuItem::Thread(cand) => format!("thread:{}", cand.reference.uri),
        MentionMenuItem::PinnedMessage(cand) => format!("pin:{}", cand.anchor_token()),
    }
}

/// Builds a stable candidate key for `/` slash items so async skill scans never shift selection (`005` / D4).
pub(crate) fn slash_item_key(item: &SlashMenuItem) -> String {
    match item {
        SlashMenuItem::LocalTemplate(tpl) => format!("tpl:{}", tpl.name),
        SlashMenuItem::Skill(skill) => format!("skill:{:?}:{}", skill.source, skill.name),
        SlashMenuItem::HarnessCommand(cmd) => {
            format!("cmd:{}:{}", cmd.harness.code(), cmd.name)
        }
        SlashMenuItem::AgyCommand { command, .. } => format!("agy:{}", command.name),
    }
}

/// Scoped rollback for a failed optimistic new-thread submission (`005` / D1):
/// restores text, references, **annotations**, images, and confirmed slash command strictly to
/// the originating workspace draft without overwriting another workspace's or newly typed draft.
/// Returns `true` iff the user was still viewing the optimistic placeholder and was switched back
/// to the restored empty-state draft.
pub(super) fn apply_optimistic_rollback_scoped(
    store: &mut WorkbenchStore,
    empty_drafts: &mut super::navigation::WorkspaceEmptyDraftCache,
    confirmed_slash_commands: &mut BTreeMap<Option<String>, ConfirmedSlashCommand>,
    payload: OptimisticRollbackPayload,
) -> bool {
    let was_viewing_temp = store.active_remote_thread.is_none()
        && store.active_thread_id.as_deref() == Some(payload.temp_thread_id.as_str());
    store.threads.retain(|t| t.id != payload.temp_thread_id);
    if was_viewing_temp {
        store.active_thread_id = None;
    }

    let mut recovered = store.draft_payload_for(None);
    recovered.text = payload.saved_draft_text;
    recovered.references = payload.saved_draft_references;
    recovered.annotations = payload.saved_draft_annotations;
    recovered.images = payload.saved_draft_images;
    recovered.files = payload.saved_draft_files;
    recovered.version = store.draft_version_for(None).saturating_add(1);

    let current_none = store.draft_payload_for(None);
    let current_none_empty = current_none.text.is_empty()
        && current_none.references.is_empty()
        && current_none.annotations.is_empty()
        && current_none.images.is_empty()
        && current_none.files.is_empty()
        && !confirmed_slash_commands.contains_key(&None);
    let same_workspace = !payload.saved_workspace_id.is_empty()
        && store.active_workspace_id == payload.saved_workspace_id;
    let owner_is_saved_ws = !payload.saved_workspace_id.is_empty()
        && empty_drafts.owner_workspace_id.as_deref()
            == Some(payload.saved_workspace_id.as_str());
    let owner_matches = empty_drafts.owner_workspace_id.is_none() || owner_is_saved_ws;

    if ((same_workspace && owner_matches) || owner_is_saved_ws) && current_none_empty {
        store.hydrate_draft_from_db(None, Some(recovered));
        if let Some(chip) = payload.saved_confirmed_slash {
            confirmed_slash_commands.insert(None, chip);
        }
        empty_drafts.owner_workspace_id = Some(payload.saved_workspace_id);
        was_viewing_temp
    } else if !payload.saved_workspace_id.is_empty() {
        empty_drafts
            .stashed
            .entry(payload.saved_workspace_id)
            .or_insert(super::navigation::StashedEmptyDraft {
                payload: recovered,
                confirmed_slash: payload.saved_confirmed_slash,
            });
        was_viewing_temp
    } else {
        if current_none_empty {
            store.hydrate_draft_from_db(None, Some(recovered));
            if let Some(chip) = payload.saved_confirmed_slash {
                confirmed_slash_commands.insert(None, chip);
            }
        }
        was_viewing_temp
    }
}

/// Pure decision for closing an invisible empty `ComposerPopupMenu::Tray` (`005` / F1+D5).
/// Note that non-stale annotations render on the dock shelf rather than inside `tray_labels`,
/// so only stale annotations, confirmed slash, images, and references keep `Tray` open.
pub(super) fn should_close_empty_tray_menu(
    menu: Option<ComposerPopupMenu>,
    has_stale_annotations: bool,
    has_confirmed_slash: bool,
    has_images: bool,
    has_references: bool,
) -> bool {
    menu == Some(ComposerPopupMenu::Tray)
        && !(has_stale_annotations || has_confirmed_slash || has_images || has_references)
}

impl WorkbenchShell {
    pub(super) fn current_contextual_error_scope(&self) -> String {
        if let Some(remote) = self.store.active_remote_thread.as_ref() {
            return remote_contextual_error_scope(&remote.host_id, &remote.summary.thread_id);
        }
        if let Some(draft) = self.store.remote_new_thread_draft.as_ref() {
            return remote_new_contextual_error_scope(&draft.host_id, &draft.shared_workspace_id);
        }
        contextual_error_scope_for(
            self.store.active_thread_id.as_deref(),
            &self.store.active_workspace_id,
        )
    }

    pub(super) fn is_active_thread_blocked_by_attention(&self) -> bool {
        self.store.active_display_thread().is_some_and(|t| {
            is_queue_dispatch_blocked_by_attention(t.has_pending_interactions(), &t.state)
        })
    }

    pub(super) fn set_submit_contextual_error_for_scope(
        &mut self,
        scope: String,
        operation: impl Into<String>,
        message: impl Into<String>,
    ) {
        self.contextual_error = Some(crate::theme::ContextualError {
            scope,
            operation: operation.into(),
            message: message.into(),
            preserved_note: Some("草稿与附件已保留，可直接重试".into()),
            retry_kind: None,
        });
    }

    pub(super) fn clear_contextual_error_if_scope_matches(&mut self, scope: &str) {
        if self
            .contextual_error
            .as_ref()
            .is_some_and(|e| e.scope == scope)
        {
            self.contextual_error = None;
        }
    }

    /// Closes `composer_menu = Some(ComposerPopupMenu::Tray)` immediately when no tray chips remain
    /// so an invisible empty tray can never intercept `Enter` (`005` / F1+D5).
    pub(super) fn close_empty_tray_menu_if_needed(&mut self) -> bool {
        let key = self.store.active_composer_draft_key();
        let has_stale = self
            .store
            .draft_annotations_for(key.as_deref())
            .iter()
            .any(|ann| self.annotation_is_stale(key.as_deref(), ann));
        let has_slash = self.active_confirmed_slash_command().is_some();
        let has_images = !self.store.draft_images_for(key.as_deref()).is_empty()
            || !self.store.draft_files_for(key.as_deref()).is_empty();
        let has_refs = !self.store.draft_references_for(key.as_deref()).is_empty();
        if should_close_empty_tray_menu(
            self.composer_menu,
            has_stale,
            has_slash,
            has_images,
            has_refs,
        ) {
            self.composer_menu = None;
            true
        } else {
            false
        }
    }

    /// Closes `ComposerPopupMenu::Usage(UsagePopoverKind::Quota)` or `LongSessionHelp` if the
    /// active session no longer supports that popover (e.g. switched to Pi, a remote thread, an
    /// unsaved draft, or Codex without a rate-limit snapshot yet).
    pub(super) fn close_unsupported_usage_quota_popover_if_needed(&mut self) -> bool {
        let supports_quota = self.store.active_remote_thread.is_none()
            && match self.store.active_harness() {
                HarnessKind::Agy => true,
                HarnessKind::Codex => self
                    .codex_rate_limits
                    .as_ref()
                    .is_some_and(|snap| !snap.is_empty()),
                HarnessKind::Pi => false,
            };
        let supports_long_session =
            !self.store.is_remote_composer_target() && self.store.active_thread_id.is_some();
        if (self.composer_menu == Some(ComposerPopupMenu::Usage(UsagePopoverKind::Quota))
            && !supports_quota)
            || (self.composer_menu
                == Some(ComposerPopupMenu::Usage(UsagePopoverKind::LongSessionHelp))
                && !supports_long_session)
        {
            self.composer_menu = None;
            true
        } else {
            false
        }
    }

    pub fn preview_draft_image(
        &mut self,
        att: ImageAttachment,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.capture_overlay_restore_focus(window, cx);
        let fallback_img = self.draft_thumb_cache.get(&att.sha256).cloned();
        let disk_path = {
            let candidate = self.attachments_dir.join(&att.rel_path);
            candidate.exists().then_some(candidate)
        };
        let title = att.display_name();
        let display_path = format!(
            "{}×{} · {}",
            att.width,
            att.height,
            att.format_size()
        );
        self.right_files.lightbox.update(cx, |lb, cx| {
            lb.open_draft_attachment(
                att.id.clone(),
                title,
                display_path,
                disk_path,
                fallback_img,
                window,
                cx,
            );
        });
        cx.notify();
    }

    fn arm_submit_guard_timeout(
        &mut self,
        guard_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.submit_guard_timeout_task = Some(cx.spawn_in(window, async move |weak, cx| {
            cx.background_executor().timer(SUBMIT_GUARD_TIMEOUT).await;
            let _ = weak.update_in(cx, |this, window, cx| {
                let Some(expired) = this.submit_guard.clear_if_id(guard_id) else {
                    return;
                };
                this.submit_guard_timeout_task = None;
                let origin_scope = expired.kind.origin_scope();
                if let PendingSubmitKind::OptimisticNewLocal {
                    temp_thread_id,
                    saved_workspace_id,
                    saved_draft_text,
                    saved_draft_references,
                    saved_draft_annotations,
                    saved_draft_images,
                    saved_draft_files,
                    saved_confirmed_slash,
                } = expired.kind
                {
                    this.rollback_optimistic_new_thread_ui(
                        OptimisticRollbackPayload {
                            temp_thread_id,
                            saved_workspace_id,
                            saved_draft_text,
                            saved_draft_references,
                            saved_draft_annotations,
                            saved_draft_images,
                            saved_draft_files,
                            saved_confirmed_slash,
                        },
                        window,
                        cx,
                    );
                }
                this.set_submit_contextual_error_for_scope(
                    origin_scope,
                    "SubmitPrompt",
                    "提交响应超时，已解除发送锁定，请重试",
                );
                this.last_core_error = Some("提交响应超时，已解除发送锁定，请重试".to_string());
                cx.notify();
            });
        }));
    }

    pub(super) fn clear_submit_guard_timeout(&mut self) {
        if !self.submit_guard.is_submitting() {
            self.submit_guard_timeout_task = None;
        }
    }

    pub(super) fn rollback_optimistic_new_thread_ui(
        &mut self,
        payload: OptimisticRollbackPayload,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let switched_back = apply_optimistic_rollback_scoped(
            &mut self.store,
            &mut self.empty_drafts,
            &mut self.confirmed_slash_commands,
            payload,
        );
        if switched_back {
            self.reset_transcript_for_thread_switch(None, window, cx);
            self.sync_composer_from_store_draft(window, cx);
            crate::remember_active_thread_id(cx, None);
        }
    }

    pub(super) fn active_confirmed_slash_command(&self) -> Option<&ConfirmedSlashCommand> {
        let active_key = self.store.active_composer_draft_key();
        self.confirmed_slash_commands.get(&active_key)
    }

    pub fn clear_active_confirmed_slash_command(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let active_key = self.store.active_composer_draft_key();
        if self.confirmed_slash_commands.remove(&active_key).is_some() {
            self.close_empty_tray_menu_if_needed();
            self.composer_textarea
                .update(cx, |textarea, cx| textarea.focus(window, cx));
            cx.notify();
        }
    }

    /// Lazily obtains or syncs the line-break-preserving `Entity<TextViewState>` for one visible
    /// `TranscriptItem::UserMessage` (`WO-013`).
    pub fn ensure_user_message_text_view(
        &mut self,
        thread_id: &str,
        item_id: &str,
        raw_content: &str,
        cx: &mut Context<Self>,
    ) -> gpui::Entity<gpui_component::text::TextViewState> {
        self.transcript
            .text_views
            .ensure_user_message(thread_id, item_id, raw_content, cx)
    }

    pub(super) fn on_composer_draft_changed(&mut self, text: String, cx: &mut Context<Self>) {
        if !self.editor_matches_target() {
            // Windows can commit the outgoing editor's marked range after navigation.
            // Keep the final text with the owner, including an empty workspace draft.
            if let Some(owner) = self.queued_messages.editor_owner.as_deref() {
                if let Some(ws) = owner.strip_prefix("empty::") {
                    if self.empty_drafts.owner_workspace_id.as_deref() == Some(ws) {
                        let payload = self.store.set_draft_text(None, text);
                        if self.core_handle.is_some() {
                            self.dispatch_core_command(UiCommand::SaveDraft { payload });
                        }
                    } else {
                        let draft = self
                            .empty_drafts
                            .stashed
                            .entry(ws.to_string())
                            .or_insert_with(|| super::navigation::StashedEmptyDraft {
                                payload: DraftPayload::empty_for(None, 0),
                                confirmed_slash: None,
                            });
                        draft.payload.text = text;
                    }
                } else {
                    let payload = self.store.set_draft_text(Some(owner), text);
                    if self.core_handle.is_some() {
                        self.dispatch_core_command(UiCommand::SaveDraft { payload });
                    }
                }
            }
            cx.notify();
            return;
        }
        if matches!(
            self.composer_menu,
            Some(ComposerPopupMenu::Tray | ComposerPopupMenu::More)
        ) {
            self.composer_menu = None;
        }
        let interrupted_ignition = self.cold_start_ignition.interrupt();
        if self.slash_menu_dismissed_text.as_deref() != Some(text.as_str()) {
            self.slash_menu_dismissed_text = None;
        }
        if self.mention_menu_dismissed_text.as_deref() != Some(text.as_str()) {
            self.mention_menu_dismissed_text = None;
        }
        let cursor = self.composer_textarea.read(cx).cursor();
        if detect_mention_trigger(&text, cursor).is_some()
            && self.mention_menu_dismissed_text.as_deref() != Some(text.as_str())
        {
            self.ensure_mention_sources_loaded(cx);
        }
        if detect_slash_trigger(&text, cursor).is_some()
            && self.slash_menu_dismissed_text.as_deref() != Some(text.as_str())
        {
            self.ensure_slash_sources_loaded(cx);
        }
        let active_key = self.store.active_composer_draft_key();
        if self.store.draft_for(active_key.as_deref()) == text {
            if interrupted_ignition {
                cx.notify();
            }
            return;
        }
        let payload = self.store.set_draft_text(active_key.as_deref(), text);
        if self.core_handle.is_some() {
            self.schedule_draft_save(payload, cx);
        }
        cx.notify();
    }

    pub(super) fn schedule_draft_save(&mut self, payload: DraftPayload, cx: &mut Context<Self>) {
        if self
            .pending_draft_flush
            .as_ref()
            .is_some_and(|prev| prev.draft_key != payload.draft_key)
        {
            self.flush_pending_draft_save();
        }
        let should_stage = self
            .pending_draft_flush
            .as_ref()
            .is_none_or(|prev| payload.version >= prev.version);
        if should_stage {
            self.pending_draft_flush = Some(payload);
        }
        self.draft_save_task = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor().timer(DRAFT_SAVE_DEBOUNCE).await;
            let _ = weak.update(cx, |this, _| {
                this.flush_pending_draft_save();
            });
        }));
    }

    pub(super) fn flush_pending_draft_save(&mut self) {
        let _ = self.flush_pending_draft_sync();
    }

    /// Synchronously flushes any debounced 250ms composer draft to `CoreRuntime` before closing
    /// the main window or switching threads (`V4-23`, P0 Red Line 6).
    pub fn flush_pending_draft_sync(&mut self) -> bool {
        self.draft_save_task = None;
        if let Some(payload) = self.pending_draft_flush.take() {
            self.dispatch_core_command(UiCommand::SaveDraft { payload });
            true
        } else {
            false
        }
    }

    /// Attaches `reference` as a deduplicated Thread Reference Chip to the currently active
    /// composer draft (local or remote thread, `M4-07`/`M4-08`/`M6-06`) without changing
    /// active thread, touching `composer_textarea`, or interrupting IME composition.
    pub fn attach_reference_to_active_composer(
        &mut self,
        reference: ThreadReference,
        cx: &mut Context<Self>,
    ) {
        self.thread_context_menu = None;
        let active_key = self.store.active_composer_draft_key();
        if let Some(payload) = self
            .store
            .attach_draft_reference(active_key.as_deref(), reference)
            && self.core_handle.is_some()
        {
            self.schedule_draft_save(payload, cx);
        }
        cx.notify();
    }

    /// Handles a GPUI `.on_drop::<DraggedThreadRef>` onto the composer dock (`M4-08`/`M6-06`).
    pub fn drop_thread_reference_into_composer(
        &mut self,
        reference: ThreadReference,
        cx: &mut Context<Self>,
    ) {
        self.drag_tracker.mark_dropped();
        self.attach_reference_to_active_composer(reference, cx);
    }

    /// Handles a GPUI `.on_drop::<gpui::ExternalPaths>` onto the composer or thread sheet (`WO-012`).
    ///
    /// Supported image files reuse the existing image attachment pipeline; any non-image file or
    /// directory is attached as a lightweight [`FilePathAttachment`] without reading file contents.
    pub fn drop_external_paths_into_composer(
        &mut self,
        paths: &[PathBuf],
        cx: &mut Context<Self>,
    ) {
        self.thread_context_menu = None;
        self.cold_start_ignition.interrupt();
        let outcome = ingest_external_paths_into_store(
            paths,
            &mut self.store,
            &self.attachments_dir,
            &mut self.last_core_error,
        );
        if self.last_core_error.as_deref() == Some(REMOTE_LOCAL_PATH_BLOCKED_MSG) {
            self.show_toast(
                crate::theme::ToastTone::Error,
                REMOTE_LOCAL_PATH_BLOCKED_MSG,
                cx,
            );
        }
        if let Some(payload) = outcome.draft_payload
            && self.core_handle.is_some()
        {
            self.schedule_draft_save(payload, cx);
        }
        cx.notify();
    }

    /// Removes one attached local file path chip from the active composer draft (`WO-012`)
    /// without touching `composer_textarea` or interrupting IME composition.
    pub fn remove_draft_file(&mut self, path: String, cx: &mut Context<Self>) {
        let active_key = self.store.active_composer_draft_key();
        if let Some(payload) = self.store.remove_draft_file(active_key.as_deref(), &path)
            && self.core_handle.is_some()
        {
            self.schedule_draft_save(payload, cx);
        }
        self.close_empty_tray_menu_if_needed();
        cx.notify();
    }

    /// Removes one Thread Reference Chip by URI from the active composer draft (`M4-08`/`M6-06`)
    /// without touching `composer_textarea` or interrupting IME composition.
    pub fn remove_draft_reference(&mut self, uri: String, cx: &mut Context<Self>) {
        let active_key = self.store.active_composer_draft_key();
        if let Some(payload) = self
            .store
            .remove_draft_reference(active_key.as_deref(), &uri)
            && self.core_handle.is_some()
        {
            self.schedule_draft_save(payload, cx);
        }
        self.close_empty_tray_menu_if_needed();
        cx.notify();
    }

    /// Removes one local image attachment chip from the active composer draft (`V3-14`) without
    /// touching `composer_textarea` or interrupting IME composition.
    pub fn remove_draft_image(&mut self, attachment_id: String, cx: &mut Context<Self>) {
        let active_key = self.store.active_composer_draft_key();
        if let Some(payload) = self
            .store
            .remove_draft_image(active_key.as_deref(), &attachment_id)
            && self.core_handle.is_some()
        {
            self.schedule_draft_save(payload, cx);
        }
        self.right_files
            .lightbox
            .update(cx, |lb, cx| lb.close_if_attachment_id(&attachment_id, cx));
        self.close_empty_tray_menu_if_needed();
        self.prune_unused_draft_thumbnails(cx);
        cx.notify();
    }

    /// Handles `Ctrl+V` / `Paste` inside the composer when the Windows clipboard carries an image
    /// bitmap/PNG or copied image file(s) (`V3-14`).
    ///
    /// Returns `true` if the paste event was handled (either attached or explicitly rejected),
    /// or `false` to let `Textarea` perform ordinary text paste untouched.
    pub(super) fn paste_clipboard_images_into_composer(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(clip) = cx.read_from_clipboard() else {
            return false;
        };
        self.paste_clipboard_item_into_composer(&clip, cx)
    }

    /// Inspects an already-read [`ClipboardItem`] (from `Textarea::on_paste` or `capture_key_down`)
    /// and intercepts clipboard image bitmaps / `CF_HDROP` image files (`V3-14`).
    pub(crate) fn paste_clipboard_item_into_composer(
        &mut self,
        clip: &ClipboardItem,
        cx: &mut Context<Self>,
    ) -> bool {
        let is_composing = self.composer_textarea.read(cx).is_composing();
        let outcome = ingest_clipboard_item_into_store(
            clip,
            is_composing,
            &mut self.store,
            &self.attachments_dir,
            &mut self.last_core_error,
        );
        if !outcome.handled {
            return false;
        }
        if self.last_core_error.as_deref() == Some(REMOTE_LOCAL_PATH_BLOCKED_MSG) {
            self.show_toast(
                crate::theme::ToastTone::Error,
                REMOTE_LOCAL_PATH_BLOCKED_MSG,
                cx,
            );
        }
        if let Some(payload) = outcome.draft_payload
            && self.core_handle.is_some()
        {
            self.schedule_draft_save(payload, cx);
        }
        cx.notify();
        true
    }

    /// Requests a strictly byte-bounded read-only excerpt for `reference` and inserts it into the
    /// active composer draft without disrupting IME composition (`M4-09`/`M6-06`).
    pub fn request_insert_thread_reference_excerpt(
        &mut self,
        reference: ThreadReference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.composer_textarea.read(cx).is_composing() {
            return;
        }
        let active_key = self.store.active_composer_draft_key();
        let target_draft_key = DraftPayload::draft_key_for(active_key.as_deref());
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::ExtractThreadReferenceExcerpt {
                target_draft_key,
                reference,
                max_bytes: DEFAULT_MANUAL_EXCERPT_MAX_BYTES,
            });
            cx.notify();
            return;
        }

        // In-memory / offline remote fallback without CoreRuntime:
        if reference.is_remote() {
            if let Some((snippet, item_seq, truncated)) = self
                .store
                .extract_cached_remote_excerpt(&reference, DEFAULT_MANUAL_EXCERPT_MAX_BYTES)
            {
                let excerpt = ThreadReferenceExcerpt {
                    target_draft_key,
                    thread_id: reference.thread_id.clone(),
                    uri: reference.canonical_uri(),
                    title: reference.title.clone(),
                    harness: reference.harness,
                    byte_len: snippet.len(),
                    excerpt: snippet,
                    item_seq,
                    truncated,
                    available: true,
                    unavailable_reason: Some("对端离线，已从本地缓存视图插入受限摘录".into()),
                };
                self.apply_thread_reference_excerpt_ready(excerpt, window, cx);
            } else {
                self.last_core_error = Some(format!(
                    "远端主机 '{}' 离线或未连通，且本地无该会话缓存摘录",
                    reference.host_id.as_deref().unwrap_or("remote")
                ));
            }
            cx.notify();
            return;
        }

        // In-memory demo fallback without CoreRuntime: read latest finalized assistant or user text.
        if let Some(thread) = self
            .store
            .threads
            .iter()
            .find(|t| t.id == reference.thread_id)
        {
            let latest_text = thread
                .transcript
                .iter()
                .rev()
                .find_map(|item| match item {
                    TranscriptItem::AssistantMessage {
                        content,
                        is_streaming: false,
                        ..
                    } if !content.trim().is_empty() => Some(content.as_str()),
                    _ => None,
                })
                .or_else(|| {
                    thread.transcript.iter().rev().find_map(|item| match item {
                        TranscriptItem::UserMessage { content, .. }
                            if !content.trim().is_empty() =>
                        {
                            Some(content.as_str())
                        }
                        _ => None,
                    })
                });
            if let Some(raw) = latest_text {
                let (snippet, truncated) =
                    truncate_utf8_bytes(raw, DEFAULT_MANUAL_EXCERPT_MAX_BYTES);
                let excerpt = ThreadReferenceExcerpt {
                    target_draft_key,
                    thread_id: reference.thread_id.clone(),
                    uri: reference.canonical_uri(),
                    title: reference.title.clone(),
                    harness: reference.harness,
                    excerpt: snippet.to_string(),
                    item_seq: None,
                    byte_len: snippet.len(),
                    truncated,
                    available: true,
                    unavailable_reason: None,
                };
                self.apply_thread_reference_excerpt_ready(excerpt, window, cx);
                cx.notify();
            }
        }
    }

    pub(super) fn apply_thread_reference_excerpt_ready(
        &mut self,
        excerpt: ThreadReferenceExcerpt,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let active_key_opt = self.store.active_composer_draft_key();
        let active_key = DraftPayload::draft_key_for(active_key_opt.as_deref());
        if excerpt.target_draft_key != active_key {
            return false;
        }
        if !excerpt.available || excerpt.excerpt.trim().is_empty() {
            if let Some(reason) = excerpt.unavailable_reason {
                self.last_core_error = Some(reason);
                return true;
            }
            return false;
        }
        // Protect active IME composition: never call `set_value` while user is composing.
        if self.composer_textarea.read(cx).is_composing() {
            return false;
        }
        if let Some(notice) = excerpt.unavailable_reason {
            self.last_core_error = Some(notice);
        }
        let block = format_manual_thread_excerpt_block(
            &excerpt.title,
            &excerpt.uri,
            &excerpt.excerpt,
            excerpt.truncated,
        );
        let current_text = self.composer_textarea.read(cx).value().to_string();
        let merged = append_excerpt_to_draft_text(&current_text, &block);
        let payload = self
            .store
            .set_draft_text(active_key_opt.as_deref(), merged.clone());
        if self.core_handle.is_some() {
            self.schedule_draft_save(payload, cx);
        }
        self.composer_textarea
            .update(cx, |textarea, cx| textarea.set_value(merged, window, cx));
        true
    }

    pub fn toggle_composer_menu(&mut self, menu: ComposerPopupMenu, cx: &mut Context<Self>) {
        if let ComposerPopupMenu::Usage(kind) = menu {
            self.toggle_usage_popover(kind, cx);
            return;
        }
        self.cold_start_ignition.interrupt();
        self.slash_menu_manual_open = false;
        self.mention_menu_manual_open = false;
        self.workspace_quick_menu = None;
        self.header_more_menu_open = false;
        self.add_workspace_menu_open = false;
        self.composer_menu = if self.composer_menu == Some(menu) {
            None
        } else {
            self.composer_menu_gen = self.composer_menu_gen.saturating_add(1);
            Some(menu)
        };
        if self.composer_menu == Some(ComposerPopupMenu::Model) && self.is_new_session_draft() {
            let active_harness = self.store.active_harness();
            let _ = self.auto_sync_new_session_harness_models(active_harness, cx);
        }
        cx.notify();
    }

    /// Toggles long-session auto-maintenance for the active local thread only (`WO-127`).
    pub fn toggle_active_thread_long_session(&mut self, cx: &mut Context<Self>) {
        if self.store.is_remote_composer_target() {
            return;
        }
        let Some(thread_id) = self.store.active_thread_id.clone() else {
            return;
        };
        let next_enabled = !self.store.is_thread_long_session_enabled(&thread_id);
        self.store
            .apply_thread_long_session_enabled(thread_id.clone(), next_enabled);
        self.dispatch_core_command(UiCommand::SetThreadLongSessionEnabled {
            thread_id,
            enabled: next_enabled,
        });
        cx.notify();
    }

    /// Toggles or mutually switches between the independent `Quota`, `Context`, and
    /// `LongSessionHelp` usage popovers.
    pub fn toggle_usage_popover(&mut self, kind: UsagePopoverKind, cx: &mut Context<Self>) {
        self.cold_start_ignition.interrupt();
        self.slash_menu_manual_open = false;
        self.mention_menu_manual_open = false;
        self.workspace_quick_menu = None;
        self.header_more_menu_open = false;
        self.add_workspace_menu_open = false;
        let is_agy_local = self.store.active_harness() == HarnessKind::Agy
            && self.store.active_remote_thread.is_none();
        let is_codex_local_with_quota = self.store.active_harness() == HarnessKind::Codex
            && self.store.active_remote_thread.is_none()
            && self
                .codex_rate_limits
                .as_ref()
                .is_some_and(|snap| !snap.is_empty());
        let supports_quota = is_agy_local || is_codex_local_with_quota;
        let supports_long_session =
            !self.store.is_remote_composer_target() && self.store.active_thread_id.is_some();
        let next = crate::composer::usage_bar::next_menu_after_usage_trigger_with_long_session(
            self.composer_menu,
            kind,
            supports_quota,
            supports_long_session,
        );
        if next.is_some() && next != self.composer_menu {
            self.composer_menu_gen = self.composer_menu_gen.saturating_add(1);
        }
        self.composer_menu = next;
        if self.composer_menu == Some(ComposerPopupMenu::Usage(UsagePopoverKind::Quota))
            && is_agy_local
            && self.store.agy_quota.is_none()
            && !self.store.agy_quota_refreshing
        {
            self.refresh_agy_quota(false, cx);
        }
        cx.notify();
    }

    /// Closes any currently open usage detail popover when clicking outside the popover card.
    pub fn dismiss_usage_popover(&mut self, cx: &mut Context<Self>) {
        let next = crate::composer::usage_bar::next_menu_after_usage_popover_mouse_down_out(
            self.composer_menu,
        );
        if next != self.composer_menu {
            self.composer_menu = next;
            cx.notify();
        }
    }

    /// Dispatches an asynchronous, non-blocking `agy --print=/usage` quota query to `CoreRuntime`.
    pub fn refresh_agy_quota(&mut self, force: bool, cx: &mut Context<Self>) {
        if self.store.agy_quota_refreshing {
            return;
        }
        self.dispatch_core_command(UiCommand::RefreshAgyQuota { force });
        cx.notify();
    }

    pub fn select_model(&mut self, model_id: String, cx: &mut Context<Self>) {
        // Remote active thread: dispatch `UpdateRemoteThreadConfig` without touching local defaults!
        if let Some(remote) = self.store.active_remote_thread.clone() {
            if self.core_handle.is_some() {
                self.dispatch_core_command(UiCommand::UpdateRemoteThreadConfig {
                    host_id: remote.host_id,
                    thread_id: remote.summary.thread_id,
                    shared_workspace_id: Some(remote.shared_workspace_id),
                    model_id: Some(model_id),
                    thinking_level: None,
                });
            } else {
                self.store.apply_remote_thread_config_updated(
                    &remote.host_id,
                    &remote.summary.thread_id,
                    Some(model_id),
                    remote.summary.thinking_level,
                );
            }
            self.composer_menu = None;
            cx.notify();
            return;
        }
        // Remote new-thread draft: update only the remote draft target (never local defaults!).
        if let Some(draft) = self.store.remote_new_thread_draft.as_mut() {
            draft.model_id = Some(model_id);
            self.composer_menu = None;
            cx.notify();
            return;
        }
        if self.store.select_model(&model_id) {
            let model_harness = self
                .store
                .available_models
                .iter()
                .find(|m| m.id == model_id)
                .map(|m| m.harness)
                .unwrap_or_else(|| self.store.active_harness());
            if self.is_new_session_draft() {
                self.model_sync
                    .mark_user_picked_in_draft(model_harness, model_id.clone());
            }
            if crate::theme::record_last_used_model_preference(model_harness, model_id.clone(), cx)
            {
                self.sync_harness_default_to_core_if_needed(model_harness, cx);
            }
            if let Some(thread_id) = self.store.active_thread_id.clone() {
                self.dispatch_core_command(UiCommand::UpdateThreadConfig {
                    thread_id,
                    model_id: Some(model_id),
                    thinking_level: Some(self.store.thinking_level),
                });
            }
        }
        self.composer_menu = None;
        cx.notify();
    }

    pub fn set_thinking_level(&mut self, level: ThinkingLevel, cx: &mut Context<Self>) {
        // Remote active thread: dispatch `UpdateRemoteThreadConfig` without touching local defaults!
        if let Some(remote) = self.store.active_remote_thread.clone() {
            if self.core_handle.is_some() {
                self.dispatch_core_command(UiCommand::UpdateRemoteThreadConfig {
                    host_id: remote.host_id,
                    thread_id: remote.summary.thread_id,
                    shared_workspace_id: Some(remote.shared_workspace_id),
                    model_id: None,
                    thinking_level: Some(level),
                });
            } else {
                self.store.apply_remote_thread_config_updated(
                    &remote.host_id,
                    &remote.summary.thread_id,
                    remote.summary.model_id,
                    Some(level),
                );
            }
            self.composer_menu = None;
            cx.notify();
            return;
        }
        // Remote new-thread draft: update only the remote draft target (never local defaults!).
        if let Some(draft) = self.store.remote_new_thread_draft.as_mut() {
            draft.thinking_level = level;
            self.composer_menu = None;
            cx.notify();
            return;
        }
        self.store.set_thinking_level(level);
        if self.is_new_session_draft() {
            let active_harness = self.store.active_harness();
            self.model_sync
                .mark_user_picked_thinking_in_draft(active_harness, level);
        }
        if let Some(thread_id) = self.store.active_thread_id.clone() {
            self.dispatch_core_command(UiCommand::UpdateThreadConfig {
                thread_id,
                model_id: Some(self.store.selected_model_id.clone()),
                thinking_level: Some(level),
            });
        }
        self.composer_menu = None;
        cx.notify();
    }

    /// Requests switching the active local `agy` ACP execution mode (`V3-09`) or Codex 3-tier
    /// permission mode (`WO-088` / `WO-091`).
    ///
    /// Security & truthfulness boundaries:
    /// - Strictly ignored on remote threads and `Pi`.
    /// - On an existing local `agy` thread, sends `UiCommand::SetAgySessionMode` and waits for
    ///   authoritative `CoreEvent::SessionModeUpdated` (never fabricates optimistic confirmation).
    /// - On an unconfirmed new `agy` draft, only allows safe non-`auto` modes (rejects `auto`).
    /// - On an existing local `Codex` thread, sends `UiCommand::SetThreadPermissionMode` (persisted
    ///   in SQLite and effective on the next `turn/start`).
    /// - On a new `Codex` draft, writes `codex_new_thread_permission_pref` and marks the draft pick
    ///   so it is staged via `UiCommand::StageNewCodexThreadPermission` before `SubmitPrompt*`.
    pub fn select_agy_session_mode(&mut self, mode_id: String, cx: &mut Context<Self>) {
        self.composer_menu = None;
        if self.store.active_remote_thread.is_some() {
            cx.notify();
            return;
        }
        match self.store.active_harness() {
            HarnessKind::Agy => {
                let normalized = workbench_core::model::AgyModeOption::normalize_mode_id(&mode_id);
                if normalized.is_empty() {
                    cx.notify();
                    return;
                }
                if let Some(thread_id) = self
                    .store
                    .active_thread_id
                    .clone()
                    .filter(|tid| !WorkbenchStore::is_optimistic_thread_id(tid))
                {
                    if self.core_handle.is_some() {
                        self.pending_agy_mode_switch =
                            Some((thread_id.clone(), normalized.clone()));
                        self.dispatch_core_command(UiCommand::SetAgySessionMode {
                            thread_id,
                            mode_id: normalized,
                        });
                    } else {
                        self.store
                            .apply_session_mode_updated(&thread_id, normalized);
                    }
                } else if let Err(msg) = self.store.set_agy_new_thread_mode_pref(&normalized) {
                    self.last_core_error = Some(msg.to_string());
                } else if self.is_new_session_draft() {
                    self.model_sync
                        .mark_user_picked_mode_in_draft(HarnessKind::Agy, normalized);
                }
            }
            HarnessKind::Codex => {
                let Some(normalized) =
                    workbench_core::model::normalize_codex_permission_mode(&mode_id)
                else {
                    cx.notify();
                    return;
                };
                if let Some(thread_id) = self
                    .store
                    .active_thread_id
                    .clone()
                    .filter(|tid| !WorkbenchStore::is_optimistic_thread_id(tid))
                {
                    if self.core_handle.is_some() {
                        self.pending_agy_mode_switch =
                            Some((thread_id.clone(), normalized.clone()));
                        self.dispatch_core_command(UiCommand::SetThreadPermissionMode {
                            thread_id,
                            mode_id: normalized,
                        });
                    } else {
                        self.store
                            .apply_session_mode_updated(&thread_id, normalized);
                    }
                } else if let Err(msg) = self
                    .store
                    .set_codex_new_thread_permission_pref(Some(&normalized))
                {
                    self.last_core_error = Some(msg.to_string());
                } else if self.is_new_session_draft() {
                    self.model_sync
                        .mark_user_picked_mode_in_draft(HarnessKind::Codex, normalized);
                }
            }
            HarnessKind::Pi => {}
        }
        cx.notify();
    }

    pub fn stop_active_turn(&mut self, cx: &mut Context<Self>) {
        self.composer_menu = None;
        if self.store.is_viewing_archived_thread() {
            return;
        }
        // Remote active thread: dispatch `StopRemoteThread` strictly to the remote host
        // (NEVER falls through to local `StopTurn`).
        if let Some(remote) = self.store.active_remote_thread.clone() {
            if !remote.summary.state.is_running() {
                return;
            }
            if self.core_handle.is_some() {
                let stop_key = remote.draft_key();
                if self.stop_pending_for.as_deref() == Some(stop_key.as_str()) {
                    return;
                }
                match self.try_dispatch_core_command(UiCommand::StopRemoteThread {
                    host_id: remote.host_id,
                    thread_id: remote.summary.thread_id,
                }) {
                    Ok(()) => {
                        self.stop_pending_for = Some(stop_key.clone());
                        self.stop_pending_timeout_task = Some(cx.spawn(async move |weak, cx| {
                            cx.background_executor()
                                .timer(Duration::from_secs(15))
                                .await;
                            let _ = weak.update(cx, |this, cx| {
                                if this.stop_pending_for.as_deref() == Some(stop_key.as_str()) {
                                    this.stop_pending_for = None;
                                    this.stop_pending_timeout_task = None;
                                    this.show_toast(
                                        crate::theme::ToastTone::Error,
                                        "远端停止未确认，请检查运行状态",
                                        cx,
                                    );
                                    cx.notify();
                                }
                            });
                        }));
                        cx.notify();
                    }
                    Err(err) => {
                        self.show_toast(crate::theme::ToastTone::Error, err, cx);
                    }
                }
            }
            return;
        }
        // Cancel any active local replay stream before settling the turn in the store.
        self.replay_stream_task = None;
        self.flush_pending_stream_deltas(true, cx);
        if self.core_handle.is_some() {
            if let Some(thread_id) = self.store.active_thread_id.clone() {
                if WorkbenchStore::is_optimistic_thread_id(&thread_id) {
                    return;
                }
                if self.stop_pending_for.as_deref() == Some(thread_id.as_str()) {
                    return;
                }
                match self.try_dispatch_core_command(UiCommand::StopTurn {
                    thread_id: thread_id.clone(),
                }) {
                    Ok(()) => {
                        self.stop_pending_for = Some(thread_id.clone());
                        self.stop_pending_timeout_task = Some(cx.spawn(async move |weak, cx| {
                            cx.background_executor()
                                .timer(Duration::from_secs(15))
                                .await;
                            let _ = weak.update(cx, |this, cx| {
                                if this.stop_pending_for.as_deref() == Some(thread_id.as_str()) {
                                    this.stop_pending_for = None;
                                    this.stop_pending_timeout_task = None;
                                    this.show_toast(
                                        crate::theme::ToastTone::Error,
                                        "停止未确认，请检查运行状态",
                                        cx,
                                    );
                                    cx.notify();
                                }
                            });
                        }));
                        cx.notify();
                    }
                    Err(err) => {
                        self.show_toast(crate::theme::ToastTone::Error, err, cx);
                    }
                }
            }
            return;
        }
        if let Some(outcome) = self.store.stop_active_turn() {
            self.transcript
                .on_turn_stopped(outcome.notice_index, &outcome.interrupted_tool_indices);
            cx.notify();
        }
    }

    pub(super) fn clear_stop_pending_for(&mut self, thread_id: &str) {
        if self.stop_pending_for.as_deref() == Some(thread_id) {
            self.stop_pending_for = None;
            self.stop_pending_timeout_task = None;
        }
    }

    fn editor_key(&self) -> String {
        self.store
            .active_composer_draft_key()
            .unwrap_or_else(|| format!("empty::{}", self.store.active_workspace_id))
    }

    fn editor_matches_target(&self) -> bool {
        self.queued_messages
            .editor_owner
            .as_ref()
            .is_none_or(|owner| owner == &self.editor_key())
    }

    fn annotation_is_stale(&self, key: Option<&str>, ann: &DraftAnnotation) -> bool {
        if blocked_diff_target(ann, key) {
            return true;
        }
        let active = key == self.store.active_composer_draft_key().as_deref();
        if active
            && let Some(preview) = &self.right_files.preview
            && preview.annotation_target_id() == ann.target_item_id
        {
            return preview
                .doc
                .text_view_markdown()
                .is_none_or(|text| stale_excerpt(ann, text, !preview.doc.is_markdown()));
        }
        let thread = if active {
            self.store.active_display_thread()
        } else {
            self.store
                .threads
                .iter()
                .find(|t| Some(t.id.as_str()) == key)
        };
        let Some(thread) = thread else {
            return false;
        };
        // A missing transcript page is not evidence that a quote was deleted. Rendered
        // Markdown and multi-message quotes are not byte-for-byte source fragments.
        ann.all_spans().any(|(id, range)| {
            let Some(item) = thread.transcript.iter().find(|item| item.id() == id) else {
                return false;
            };
            match item {
                TranscriptItem::UserMessage { content, .. }
                | TranscriptItem::AssistantMessage { content, .. } => {
                    content.get(range).is_none()
                        || (ann.extra_ranges.is_empty() && stale_excerpt(ann, content, false))
                }
                _ => false,
            }
        })
    }

    fn reject_stale_annotations(
        &mut self,
        key: &str,
        annotations: &[DraftAnnotation],
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if annotations
            .iter()
            .any(|ann| self.annotation_is_stale(Some(key), ann))
            || has_stale_annotations(annotations)
        {
            self.show_toast(crate::theme::ToastTone::Error, STALE_NOTICE, cx);
            return Err(STALE_NOTICE.into());
        }
        Ok(())
    }

    fn can_submit_current_draft(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.editor_matches_target() || self.is_any_input_composing(cx) || self.palette.open {
            return false;
        }
        let key = self.store.active_composer_draft_key();
        if self
            .store
            .draft_annotations_for(key.as_deref())
            .iter()
            .any(|ann| self.annotation_is_stale(key.as_deref(), ann))
        {
            self.show_toast(crate::theme::ToastTone::Error, STALE_NOTICE, cx);
            return false;
        }
        true
    }

    pub fn submit_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.send_or_queue(ComposerSubmitMode::Default, window, cx);
    }

    /// Explicit "加入排队" menu entry point that enqueues the current draft onto the active
    /// thread's queue (`WO-014` / `WO-134`).
    pub fn enqueue_composer_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.send_or_queue(ComposerSubmitMode::ForceQueue, window, cx);
    }

    /// Secondary Enter (`Ctrl+Enter`, or `Cmd+Enter` on macOS) (`WO-134`):
    /// - When the composer has submittable content (text, annotations, images, files, or slash),
    ///   bypasses the running queue and immediately sends/steers the current draft.
    /// - When the composer is empty and queued messages exist, preserves legacy steer-all-queued.
    pub fn submit_or_steer_all_queued(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_any_input_composing(cx) {
            return;
        }
        let textarea_text = self.composer_textarea.read(cx).value().to_string();
        let active_key = self.store.active_composer_draft_key();
        let has_draft = has_submittable_draft_content(
            &textarea_text,
            self.store.draft_annotations_for(active_key.as_deref()),
            self.store.draft_images_for(active_key.as_deref()),
            self.store.draft_files_for(active_key.as_deref()),
            self.active_confirmed_slash_command().is_some(),
        );
        let has_queued = self
            .active_queue_key()
            .is_some_and(|key| !self.queued_messages.is_empty_for(&key));
        match decide_secondary_enter_action(has_draft, has_queued) {
            SecondaryEnterAction::DirectSendDraft => {
                self.send_or_queue(ComposerSubmitMode::BypassQueueDirectSend, window, cx);
            }
            SecondaryEnterAction::SendAllQueued => {
                self.send_all_queued(window, cx);
            }
            SecondaryEnterAction::Noop => {
                if !self
                    .store
                    .draft_references_for(active_key.as_deref())
                    .is_empty()
                {
                    self.send_or_queue(ComposerSubmitMode::BypassQueueDirectSend, window, cx);
                }
            }
        }
    }

    fn send_or_queue(
        &mut self,
        mode: ComposerSubmitMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_any_input_composing(cx) {
            return;
        }
        // Safety net: clear any stale lock that exceeded `SUBMIT_GUARD_TIMEOUT` even before the
        // background timeout timer fires.
        if let Some(expired) = self
            .submit_guard
            .expire_if_timed_out(Instant::now(), SUBMIT_GUARD_TIMEOUT)
        {
            self.submit_guard_timeout_task = None;
            if let PendingSubmitKind::OptimisticNewLocal {
                temp_thread_id,
                saved_workspace_id,
                saved_draft_text,
                saved_draft_references,
                saved_draft_annotations,
                saved_draft_images,
                saved_draft_files,
                saved_confirmed_slash,
            } = expired.kind
            {
                self.rollback_optimistic_new_thread_ui(
                    OptimisticRollbackPayload {
                        temp_thread_id,
                        saved_workspace_id,
                        saved_draft_text,
                        saved_draft_references,
                        saved_draft_annotations,
                        saved_draft_images,
                        saved_draft_files,
                        saved_confirmed_slash,
                    },
                    window,
                    cx,
                );
            }
        }
        // Re-entrancy guard: block rapid button clicks and repeated Enter presses while an
        // in-flight submission (new thread, follow-up, or remote prompt) is awaiting receipt.
        if self.submit_guard.is_submitting() || !self.can_submit_current_draft(cx) {
            return;
        }
        let textarea_text = self.composer_textarea.read(cx).value().to_string();
        // D1 unified action gate: `send_or_queue` shares the exact same `resolve_composer_actions`
        // state machine as the rendered buttons/hints so stopping, disconnected remote hosts,
        // pending interactions, archived threads, remote images, and stale annotations NEVER
        // enqueue or wipe the draft.
        let actions = self.compute_composer_actions(Some(&textarea_text));
        if !actions.can_send_or_queue {
            if actions.stop_pending {
                self.show_toast(
                    crate::theme::ToastTone::Info,
                    "正在停止当前运行，请稍候",
                    cx,
                );
            } else if let Some(reason) = actions.blocked_reason {
                let tone = if actions.primary == crate::composer::ComposerPrimaryAction::GoPending {
                    crate::theme::ToastTone::Info
                } else {
                    crate::theme::ToastTone::Error
                };
                self.show_toast(tone, reason, cx);
            }
            return;
        }
        let active_draft_key = self.store.active_composer_draft_key();
        let active_harness = self.store.active_harness();
        let confirmed_slash = self
            .confirmed_slash_commands
            .get(&active_draft_key)
            .cloned();
        let raw_without_files = match confirmed_slash {
            Some(ref chip) => chip.compose_submit_text_for_harness(active_harness, &textarea_text),
            None => textarea_text.clone(),
        };
        let draft_files = self
            .store
            .draft_files_for(active_draft_key.as_deref())
            .to_vec();
        let is_remote_target = self.store.is_remote_composer_target();
        let raw = match compose_prompt_for_target(is_remote_target, &raw_without_files, &draft_files)
        {
            Ok(composed) => composed,
            Err(msg) => {
                self.last_core_error = Some(msg.to_string());
                self.show_toast(crate::theme::ToastTone::Error, msg, cx);
                cx.notify();
                return;
            }
        };
        let annotations = self
            .store
            .draft_annotations_for(active_draft_key.as_deref());
        let has_images = !self
            .store
            .draft_images_for(active_draft_key.as_deref())
            .is_empty();
        if raw.trim().is_empty() && annotations.is_empty() && !has_images {
            return;
        }
        // Recheck Git once per action, before clearing the draft or cancelling its save.
        let queued =
            if should_enqueue_submission(mode, self.is_active_thread_running_for_queue()) {
            let Some(key) = self.active_queue_key() else {
                self.show_toast(
                    crate::theme::ToastTone::Info,
                    "请先发送首条消息，再将后续消息加入队列",
                    cx,
                );
                return;
            };
            let Some((_, cleared)) = enqueue_draft_into_queue(
                &mut self.store,
                &mut self.confirmed_slash_commands,
                &mut self.queued_messages,
                &key,
                textarea_text.clone(),
            ) else {
                self.show_toast(crate::theme::ToastTone::Error, STALE_NOTICE, cx);
                return;
            };
            Some(cleared)
        } else {
            if has_stale_annotations(annotations) {
                self.show_toast(crate::theme::ToastTone::Error, STALE_NOTICE, cx);
                return;
            }
            None
        };
        self.cold_start_ignition.interrupt();
        self.composer_menu = None;
        self.workspace_quick_menu = None;
        self.header_more_menu_open = false;
        self.slash_menu_manual_open = false;
        self.slash_menu_dismissed_text = None;
        self.mention_menu_manual_open = false;
        self.mention_menu_dismissed_text = None;
        self.mention_menu_selected_index = 0;
        self.thread_context_menu = None;
        self.annotation_popover = None;
        self.draft_save_task = None;
        self.pending_draft_flush = None;

        if let Some(cleared_payload) = queued {
            if self.core_handle.is_some() {
                self.dispatch_core_command(UiCommand::SaveDraft {
                    payload: cleared_payload,
                });
            }
            self.prune_unused_draft_thumbnails(cx);
            self.composer_textarea
                .update(cx, |textarea, cx| textarea.set_value("", window, cx));
            self.sync_composer_placeholder(window, cx);
            cx.notify();
            return;
        }
        if let Some(remote) = self.store.active_remote_thread.clone() {
            let draft_key = remote.draft_key();
            let draft_payload = self.store.draft_payload_for(Some(&draft_key));
            if self.core_handle.is_some() {
                let Some(guard_id) = self.submit_guard.try_begin(
                    PendingSubmitKind::Remote {
                        host_id: remote.host_id.clone(),
                        thread_id: remote.summary.thread_id.clone(),
                        draft_key: draft_key.clone(),
                    },
                    Instant::now(),
                ) else {
                    return;
                };
                let origin_scope =
                    remote_contextual_error_scope(&remote.host_id, &remote.summary.thread_id);
                let cmd = if draft_payload.annotations.is_empty() {
                    UiCommand::SendRemoteThreadPrompt {
                        host_id: remote.host_id,
                        thread_id: remote.summary.thread_id,
                        shared_workspace_id: Some(remote.shared_workspace_id),
                        content: raw,
                        references: draft_payload.references,
                        draft_key,
                        draft_version: draft_payload.version,
                    }
                } else {
                    UiCommand::SendRemoteAnnotatedPrompt {
                        host_id: remote.host_id,
                        thread_id: remote.summary.thread_id,
                        shared_workspace_id: Some(remote.shared_workspace_id),
                        content: raw,
                        references: draft_payload.references,
                        annotations: draft_payload.annotations,
                        draft_key,
                        draft_version: draft_payload.version,
                    }
                };
                match self.try_dispatch_core_command(cmd) {
                    Ok(()) => {
                        self.clear_contextual_error_if_scope_matches(&origin_scope);
                        self.button_sweep.trigger(
                            crate::theme::motion::BottomEdgeSweepState::COMPOSER_SEND_KEY,
                            Instant::now(),
                            cx.reduce_motion(),
                        );
                        self.arm_submit_guard_timeout(guard_id, window, cx);
                    }
                    Err(err) => {
                        self.submit_guard.cancel_active();
                        self.set_submit_contextual_error_for_scope(
                            origin_scope,
                            "SendRemoteThreadPrompt",
                            err,
                        );
                    }
                }
            }
            cx.notify();
            return;
        }

        if let Some(remote_draft) = self.store.remote_new_thread_draft.clone() {
            let draft_key = remote_draft.draft_key();
            let draft_payload = self.store.draft_payload_for(Some(&draft_key));
            if self.core_handle.is_some() {
                let Some(guard_id) = self.submit_guard.try_begin(
                    PendingSubmitKind::RemoteNew {
                        host_id: remote_draft.host_id.clone(),
                        shared_workspace_id: remote_draft.shared_workspace_id.clone(),
                        draft_key: draft_key.clone(),
                    },
                    Instant::now(),
                ) else {
                    return;
                };
                let origin_scope = remote_new_contextual_error_scope(
                    &remote_draft.host_id,
                    &remote_draft.shared_workspace_id,
                );
                let cmd = UiCommand::CreateRemoteThread {
                    host_id: remote_draft.host_id,
                    shared_workspace_id: remote_draft.shared_workspace_id,
                    harness: remote_draft.harness,
                    model_id: remote_draft.model_id,
                    thinking_level: Some(remote_draft.thinking_level),
                    first_prompt: raw,
                    annotations: draft_payload.annotations,
                };
                match self.try_dispatch_core_command(cmd) {
                    Ok(()) => {
                        self.clear_contextual_error_if_scope_matches(&origin_scope);
                        self.button_sweep.trigger(
                            crate::theme::motion::BottomEdgeSweepState::COMPOSER_SEND_KEY,
                            Instant::now(),
                            cx.reduce_motion(),
                        );
                        self.arm_submit_guard_timeout(guard_id, window, cx);
                    }
                    Err(err) => {
                        self.submit_guard.cancel_active();
                        self.set_submit_contextual_error_for_scope(
                            origin_scope,
                            "CreateRemoteThread",
                            err,
                        );
                    }
                }
            }
            cx.notify();
            return;
        }

        if self.core_handle.is_some() {
            let workspace_id = self.store.active_workspace_id.clone();
            if self.store.active_thread_id.is_none() && workspace_id.is_empty() {
                self.open_projects_panel(window, cx);
                return;
            }
            let thread_id = self.store.active_thread_id.clone();
            if thread_id
                .as_deref()
                .is_some_and(WorkbenchStore::is_optimistic_thread_id)
            {
                return;
            }
            let draft_payload = self.store.draft_payload_for(thread_id.as_deref());
            let harness = self.store.active_harness();
            let model_id = Some(self.store.selected_model_id.clone());
            let thinking_level = Some(self.store.thinking_level);
            let origin = SubmitOrigin::user(thread_id.as_deref(), draft_payload.version);
            let references = draft_payload.references;
            let annotations = draft_payload.annotations;
            let images = draft_payload.images;
            let files = draft_payload.files;

            if thread_id.is_none() {
                let new_session_mode =
                    super::resolve_draft_new_session_mode_for_record(&self.store, harness);
                if crate::theme::record_last_used_model_preference(
                    harness,
                    self.store.selected_model_id.clone(),
                    cx,
                ) {
                    self.sync_harness_default_to_core_if_needed(harness, cx);
                }
                self.model_sync.clear_all_user_picked_in_draft();
                // 0ms optimistic new local thread: immediately insert placeholder thread & user
                // message (with reference chips, annotations & image attachments), switch view,
                // and clear composer before backend confirmation arrives.
                let Some(temp_thread_id) = self.store.begin_optimistic_new_thread_with_media(
                    &raw,
                    references.clone(),
                    annotations.clone(),
                    images.clone(),
                ) else {
                    return;
                };
                let saved_confirmed_slash = self.confirmed_slash_commands.remove(&None);
                let Some(guard_id) = self.submit_guard.try_begin(
                    PendingSubmitKind::OptimisticNewLocal {
                        temp_thread_id: temp_thread_id.clone(),
                        saved_workspace_id: workspace_id.clone(),
                        saved_draft_text: textarea_text.clone(),
                        saved_draft_references: references.clone(),
                        saved_draft_annotations: annotations.clone(),
                        saved_draft_images: images.clone(),
                        saved_draft_files: files.clone(),
                        saved_confirmed_slash: saved_confirmed_slash.clone(),
                    },
                    Instant::now(),
                ) else {
                    let _ = apply_optimistic_rollback_scoped(
                        &mut self.store,
                        &mut self.empty_drafts,
                        &mut self.confirmed_slash_commands,
                        OptimisticRollbackPayload {
                            temp_thread_id,
                            saved_workspace_id: workspace_id,
                            saved_draft_text: textarea_text,
                            saved_draft_references: references,
                            saved_draft_annotations: annotations,
                            saved_draft_images: images,
                            saved_draft_files: files,
                            saved_confirmed_slash,
                        },
                    );
                    return;
                };
                self.reset_transcript_for_thread_switch(None, window, cx);
                self.layout.set_sidebar_nav(self.store.nav_tab);
                self.composer_textarea
                    .update(cx, |textarea, cx| textarea.set_value("", window, cx));

                let origin_scope = contextual_error_scope_for(None, &workspace_id);
                if harness == HarnessKind::Codex {
                    let _ = self.try_dispatch_core_command(
                        UiCommand::StageNewCodexThreadPermission {
                            mode_id: new_session_mode.clone(),
                        },
                    );
                }
                let new_thread_cmd = if images.is_empty() && annotations.is_empty() {
                    UiCommand::SubmitPrompt {
                        workspace_id,
                        thread_id: None,
                        content: raw,
                        harness,
                        model_id,
                        thinking_level,
                        origin,
                        references,
                    }
                } else {
                    UiCommand::SubmitMediaPrompt {
                        workspace_id,
                        thread_id: None,
                        content: raw,
                        harness,
                        model_id,
                        thinking_level,
                        origin,
                        references,
                        annotations,
                        images,
                    }
                };
                match self.try_dispatch_core_command(new_thread_cmd) {
                    Ok(()) => {
                        self.clear_contextual_error_if_scope_matches(&origin_scope);
                        if let Some(mode_id) = new_session_mode {
                            crate::theme::record_last_new_session_mode_preference(
                                harness, mode_id, cx,
                            );
                        }
                        let now = Instant::now();
                        let reduced = cx.reduce_motion();
                        self.button_sweep.trigger(
                            crate::theme::motion::BottomEdgeSweepState::COMPOSER_SEND_KEY,
                            now,
                            reduced,
                        );
                        self.turn_start_sweep.trigger(&temp_thread_id, now, reduced);
                        self.arm_submit_guard_timeout(guard_id, window, cx);
                    }
                    Err(err) => {
                        if harness == HarnessKind::Codex {
                            let _ = self.try_dispatch_core_command(
                                UiCommand::StageNewCodexThreadPermission { mode_id: None },
                            );
                        }
                        if let Some(PendingSubmitGuard {
                            kind:
                                PendingSubmitKind::OptimisticNewLocal {
                                    temp_thread_id,
                                    saved_workspace_id,
                                    saved_draft_text,
                                    saved_draft_references,
                                    saved_draft_annotations,
                                    saved_draft_images,
                                    saved_draft_files,
                                    saved_confirmed_slash,
                                },
                            ..
                        }) = self.submit_guard.cancel_active()
                        {
                            self.rollback_optimistic_new_thread_ui(
                                OptimisticRollbackPayload {
                                    temp_thread_id,
                                    saved_workspace_id,
                                    saved_draft_text,
                                    saved_draft_references,
                                    saved_draft_annotations,
                                    saved_draft_images,
                                    saved_draft_files,
                                    saved_confirmed_slash,
                                },
                                window,
                                cx,
                            );
                        }
                        self.set_submit_contextual_error_for_scope(
                            origin_scope,
                            "SubmitPrompt",
                            err,
                        );
                    }
                }
                cx.notify();
                return;
            }

            let existing_tid = thread_id.clone().expect("checked Some above");
            let existing_scope = existing_tid.clone();
            let Some(guard_id) = self.submit_guard.try_begin(
                PendingSubmitKind::ExistingLocal {
                    thread_id: existing_tid,
                },
                Instant::now(),
            ) else {
                return;
            };
            let cmd = if !images.is_empty() {
                UiCommand::SubmitMediaPrompt {
                    workspace_id,
                    thread_id,
                    content: raw,
                    harness,
                    model_id,
                    thinking_level,
                    origin,
                    references,
                    annotations,
                    images,
                }
            } else if annotations.is_empty() {
                UiCommand::SubmitPrompt {
                    workspace_id,
                    thread_id,
                    content: raw,
                    harness,
                    model_id,
                    thinking_level,
                    origin,
                    references,
                }
            } else {
                UiCommand::SubmitAnnotatedPrompt {
                    workspace_id,
                    thread_id,
                    content: raw,
                    harness,
                    model_id,
                    thinking_level,
                    origin,
                    references,
                    annotations,
                }
            };
            match self.try_dispatch_core_command(cmd) {
                Ok(()) => {
                    self.clear_contextual_error_if_scope_matches(&existing_scope);
                    self.button_sweep.trigger(
                        crate::theme::motion::BottomEdgeSweepState::COMPOSER_SEND_KEY,
                        Instant::now(),
                        cx.reduce_motion(),
                    );
                    self.arm_submit_guard_timeout(guard_id, window, cx);
                }
                Err(err) => {
                    self.submit_guard.cancel_active();
                    self.set_submit_contextual_error_for_scope(existing_scope, "SubmitPrompt", err);
                }
            }
            cx.notify();
            return;
        }

        let prev_thread_id = self.store.active_thread_id.clone();
        let was_new_session = self.is_new_session_draft();
        let new_session_harness = self.store.active_harness();
        let new_session_model = self.store.selected_model_id.clone();
        let new_session_mode = was_new_session
            .then(|| {
                super::resolve_draft_new_session_mode_for_record(&self.store, new_session_harness)
            })
            .flatten();
        if let Some(new_tid) = self.store.submit_message(&raw_without_files) {
            if was_new_session {
                crate::theme::record_last_used_model_preference(
                    new_session_harness,
                    new_session_model,
                    cx,
                );
                if let Some(mode_id) = new_session_mode {
                    crate::theme::record_last_new_session_mode_preference(
                        new_session_harness,
                        mode_id,
                        cx,
                    );
                }
                if new_session_harness == HarnessKind::Agy
                    && let Some(safe_mode) = self.store.take_safe_agy_new_thread_mode_pref()
                {
                    self.store.apply_session_mode_updated(&new_tid, safe_mode);
                } else if new_session_harness == HarnessKind::Codex
                    && let Some(codex_mode) = self.store.take_codex_new_thread_permission_pref()
                {
                    self.store.apply_session_mode_updated(&new_tid, codex_mode);
                }
                self.model_sync.clear_all_user_picked_in_draft();
            }
            let now = Instant::now();
            let reduced = cx.reduce_motion();
            self.button_sweep.trigger(
                crate::theme::motion::BottomEdgeSweepState::COMPOSER_SEND_KEY,
                now,
                reduced,
            );
            if let Some(tid) = self.store.active_thread_id.as_deref() {
                self.turn_start_sweep.trigger(tid, now, reduced);
            }
            self.confirmed_slash_commands.remove(&active_draft_key);
            let created_or_switched = prev_thread_id != self.store.active_thread_id;
            if created_or_switched {
                self.reset_transcript_for_thread_switch(None, window, cx);
            } else if let Some(thread) = self.store.active_thread()
                && let Some(last_idx) = thread.transcript.len().checked_sub(1)
            {
                self.transcript.on_user_message_appended(last_idx);
            }
            self.layout.set_sidebar_nav(self.store.nav_tab);
            self.composer_textarea
                .update(cx, |textarea, cx| textarea.set_value("", window, cx));
            self.sync_composer_placeholder(window, cx);
            cx.notify();
        }
    }

    pub(super) fn active_queue_key(&self) -> Option<String> {
        if let Some(ref remote) = self.store.active_remote_thread {
            Some(remote.draft_key())
        } else {
            self.store
                .active_thread_id
                .clone()
                .filter(|tid| !WorkbenchStore::is_optimistic_thread_id(tid))
        }
    }

    pub(super) fn is_active_thread_running_for_queue(&self) -> bool {
        if let Some(ref remote) = self.store.active_remote_thread {
            remote.summary.state.is_running()
        } else {
            self.store
                .active_thread()
                .is_some_and(is_thread_running_for_queue)
        }
    }

    pub(super) fn compute_composer_actions(
        &self,
        live_text_override: Option<&str>,
    ) -> crate::composer::ComposerActions {
        let thread_key = self.active_queue_key();
        let queued_count = thread_key
            .as_deref()
            .map(|k| self.queued_messages.previews_for(k).len())
            .unwrap_or(0);
        let key = self.store.active_composer_draft_key();
        let has_stale = self
            .store
            .draft_annotations_for(key.as_deref())
            .iter()
            .any(|ann| self.annotation_is_stale(key.as_deref(), ann));
        let is_remote = self.store.is_remote_composer_target();
        let remote_host_for_conn = self
            .store
            .active_remote_thread
            .as_ref()
            .map(|r| r.host_id.as_str())
            .or_else(|| {
                self.store
                    .remote_new_thread_draft
                    .as_ref()
                    .map(|d| d.host_id.as_str())
            });
        let remote_disconnected = remote_host_for_conn.is_some_and(|hid| {
            self.store
                .remote_host_states
                .get(hid)
                .is_some_and(|st| {
                    matches!(
                        st.status,
                        workbench_core::model::PeerConnectionStatus::Offline
                            | workbench_core::model::PeerConnectionStatus::Revoked
                    )
                })
        });
        let is_archived = self.store.is_viewing_archived_thread();
        let draft_text = match live_text_override {
            Some(text) => text,
            None => self.store.draft_for(key.as_deref()),
        };
        let draft_images = self.store.draft_images_for(key.as_deref());
        let draft_files = self.store.draft_files_for(key.as_deref());
        let draft_annotations = self.store.draft_annotations_for(key.as_deref());
        let has_images = !draft_images.is_empty();
        let has_refs = !self.store.draft_references_for(key.as_deref()).is_empty();
        let has_slash = self.active_confirmed_slash_command().is_some();
        let has_valid_draft = has_submittable_draft_content(
            draft_text,
            draft_annotations,
            draft_images,
            draft_files,
            has_slash,
        );
        let has_only_references = has_refs && !has_valid_draft;
        // D1: Local threads in `NeedsAttention` (awaiting approval/question) remain stoppable so
        // users never lose the Stop affordance while blocked on an active interaction.
        let is_local_stoppable = !is_remote
            && self.store.active_thread().is_some_and(|t| {
                is_thread_running_for_queue(t)
                    || matches!(t.state, ThreadRunState::NeedsAttention)
            });
        let is_remote_running = self
            .store
            .active_remote_thread
            .as_ref()
            .is_some_and(|r| r.summary.state.is_running());
        let is_optimistic_local = !is_remote
            && self
                .store
                .active_thread_id
                .as_deref()
                .is_some_and(WorkbenchStore::is_optimistic_thread_id);
        let stop_pending = if let Some(ref remote) = self.store.active_remote_thread {
            self.stop_pending_for.as_deref() == Some(remote.draft_key().as_str())
        } else {
            self.store.active_thread_id.is_some()
                && self.stop_pending_for == self.store.active_thread_id
        };
        // D1: `NeedsAttention` itself blocks send/queue even before `pending_interactions`
        // list catches up, while local threads keep Stop enabled via `is_local_stoppable`.
        let has_pending_interaction = self.store.active_display_thread().is_some_and(|t| {
            t.has_pending_interactions() || matches!(t.state, ThreadRunState::NeedsAttention)
        });
        crate::composer::resolve_composer_actions(
            is_archived,
            is_remote,
            remote_disconnected,
            has_images,
            has_stale,
            has_valid_draft,
            has_only_references,
            self.submit_guard.is_submitting(),
            stop_pending,
            is_local_stoppable,
            is_remote_running,
            is_optimistic_local,
            has_pending_interaction,
            queued_count,
        )
    }

    pub(super) fn build_composer_queued_messages_state(&self) -> ComposerQueuedMessagesState {
        let thread_key = self.active_queue_key();
        let is_running = self.is_active_thread_running_for_queue();
        let items = thread_key
            .as_deref()
            .map(|k| self.queued_messages.previews_for(k))
            .unwrap_or_default();
        let key = self.store.active_composer_draft_key();
        let stale: Vec<String> = self
            .store
            .draft_annotations_for(key.as_deref())
            .iter()
            .filter(|ann| self.annotation_is_stale(key.as_deref(), ann))
            .map(|ann| ann.id.clone())
            .collect();
        let target = self
            .store
            .active_display_thread()
            .map(|thread| thread.title.clone())
            .unwrap_or_default();
        let execution_plan = if self.store.active_remote_thread().is_none() {
            self.store.active_thread().and_then(|thread| {
                self.store
                    .agy_plan_for(&thread.id)
                    .filter(|plan| !plan.is_empty())
                    .map(|plan| ComposerExecutionPlanState {
                        thread_id: thread.id.clone(),
                        plan: plan.clone(),
                    })
            })
        } else {
            None
        };
        let actions = self.compute_composer_actions(None);
        ComposerQueuedMessagesState {
            is_running,
            items,
            stale,
            target,
            permission: self
                .store
                .active_display_thread()
                .and_then(|thread| thread.permission_mode.clone()),
            execution_plan,
            actions,
        }
    }

    /// Toggles the collapsible execution plan checklist above the main composer (`WO-050` AC-3).
    pub fn toggle_composer_plan_expanded(&mut self, thread_id: String, cx: &mut Context<Self>) {
        let mut state = cx
            .try_global::<ComposerPlanExpansionState>()
            .cloned()
            .unwrap_or_default();
        if !state.expanded_threads.remove(&thread_id) {
            state.expanded_threads.insert(thread_id);
        }
        cx.set_global(state);
        cx.notify();
    }

    pub(super) fn sync_composer_placeholder(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if (self.queued_messages.editor_owner.is_none() || !self.editor_matches_target())
            && !self.composer_textarea.read(cx).is_composing()
        {
            self.sync_editor_contents(window, cx);
        }
        let is_running = self.is_active_thread_running_for_queue();
        let queued_count = self
            .active_queue_key()
            .map_or(0, |key| self.queued_messages.len_for(&key));
        let desired = build_composer_placeholder(is_running, queued_count);
        if self.last_composer_placeholder != desired {
            self.last_composer_placeholder = desired;
            self.composer_textarea.update(cx, |textarea, cx| {
                textarea.set_placeholder(desired, window, cx);
            });
        }
    }

    /// Removes a queued message from the active thread's queue and restores its full payload into
    /// the composer for editing (`WO-014`).
    pub fn edit_queued_message(
        &mut self,
        msg_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.composer_textarea.read(cx).is_composing() {
            return;
        }
        let Some(thread_key) = self.active_queue_key() else {
            return;
        };
        let key = Some(thread_key.as_str());
        if !self.store.draft_for(key).is_empty()
            || !self.store.draft_images_for(key).is_empty()
            || !self.store.draft_files_for(key).is_empty()
            || !self.store.draft_references_for(key).is_empty()
            || !self.store.draft_annotations_for(key).is_empty()
            || self.active_confirmed_slash_command().is_some()
        {
            self.show_toast(
                crate::theme::ToastTone::Info,
                "请先处理当前草稿，再编辑排队消息",
                cx,
            );
            return;
        }
        self.composer_menu = None;
        let Some(item) = self.queued_messages.remove_by_id(&thread_key, msg_id) else {
            return;
        };
        let restored_text = item.text.clone();
        let restored_payload = restore_queued_message_to_store_draft(
            &mut self.store,
            &mut self.confirmed_slash_commands,
            &thread_key,
            item,
        );
        if self.core_handle.is_some() {
            self.schedule_draft_save(restored_payload, cx);
        }
        self.composer_textarea.update(cx, |textarea, cx| {
            textarea.set_value(restored_text, window, cx);
            textarea.focus(window, cx);
        });
        self.sync_composer_placeholder(window, cx);
        cx.notify();
    }

    /// Deletes a single queued message from the active thread's queue (`WO-014`).
    pub fn delete_queued_message(
        &mut self,
        msg_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(thread_key) = self.active_queue_key() else {
            return;
        };
        if self
            .queued_messages
            .remove_by_id(&thread_key, msg_id)
            .is_some()
        {
            self.sync_composer_placeholder(window, cx);
            cx.notify();
        }
    }

    /// Remove only after dispatch so a stale item keeps its FIFO position.
    pub fn steer_queued_message(
        &mut self,
        msg_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_any_input_composing(cx) || !self.editor_matches_target() {
            return;
        }
        if self.store.is_viewing_archived_thread() {
            self.show_toast(
                crate::theme::ToastTone::Error,
                "已归档会话仅支持查看，请先取消归档再继续对话",
                cx,
            );
            return;
        }
        if self.is_active_thread_blocked_by_attention() {
            self.show_toast(
                crate::theme::ToastTone::Info,
                "当前有待处理交互，请在待处理面板或问题卡中操作",
                cx,
            );
            return;
        }
        let is_stopping = if let Some(ref remote) = self.store.active_remote_thread {
            self.stop_pending_for.as_deref() == Some(remote.draft_key().as_str())
        } else {
            self.store.active_thread_id.is_some()
                && self.stop_pending_for == self.store.active_thread_id
        };
        if is_stopping {
            self.show_toast(
                crate::theme::ToastTone::Info,
                "正在停止当前运行，请稍候",
                cx,
            );
            return;
        }
        let Some(thread_key) = self.active_queue_key() else {
            return;
        };
        let Some(item) = self
            .queued_messages
            .queues
            .get(&thread_key)
            .and_then(|items| items.iter().find(|msg| msg.id == msg_id))
        else {
            return;
        };
        let harness = self.store.active_harness();
        let is_remote = self.store.active_remote_thread.is_some();
        let resolved = match merge_queued_messages_for_target(
            std::slice::from_ref(item),
            harness,
            is_remote,
        ) {
            Ok(Some(resolved)) => resolved,
            Ok(None) => return,
            Err(msg) => {
                self.last_core_error = Some(msg.to_string());
                self.show_toast(crate::theme::ToastTone::Error, msg, cx);
                cx.notify();
                return;
            }
        };

        let dispatch_res = if let Some(remote) = self.store.active_remote_thread.clone() {
            self.dispatch_resolved_to_remote_thread(
                remote.host_id,
                remote.summary.thread_id,
                remote.shared_workspace_id,
                thread_key.clone(),
                resolved,
                cx,
            )
        } else {
            self.dispatch_resolved_to_local_thread(&thread_key, resolved, cx)
        };

        if dispatch_res.is_ok() {
            let _ = self.queued_messages.remove_by_id(&thread_key, msg_id);
        }
        self.sync_composer_placeholder(window, cx);
        cx.notify();
    }

    /// Explicitly send or steer the whole queue, including the current draft.
    pub fn send_all_queued(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.submit_guard.is_submitting() || !self.can_submit_current_draft(cx) {
            return;
        }
        let textarea_text = self.composer_textarea.read(cx).value().to_string();
        if self.store.is_viewing_archived_thread() {
            self.show_toast(
                crate::theme::ToastTone::Error,
                "已归档会话仅支持查看，请先取消归档再继续对话",
                cx,
            );
            return;
        }
        if self.is_active_thread_blocked_by_attention() {
            self.show_toast(
                crate::theme::ToastTone::Info,
                "当前有待处理交互，请在待处理面板或问题卡中操作",
                cx,
            );
            return;
        }
        let is_stopping = if let Some(ref remote) = self.store.active_remote_thread {
            self.stop_pending_for.as_deref() == Some(remote.draft_key().as_str())
        } else {
            self.store.active_thread_id.is_some()
                && self.stop_pending_for == self.store.active_thread_id
        };
        if is_stopping {
            self.show_toast(
                crate::theme::ToastTone::Info,
                "正在停止当前运行，请稍候",
                cx,
            );
            return;
        }
        let Some(thread_key) = self.active_queue_key() else {
            self.submit_composer(window, cx);
            return;
        };
        let draft_payload = self.store.draft_payload_for(Some(&thread_key));
        let confirmed_slash = self
            .confirmed_slash_commands
            .get(&Some(thread_key.clone()))
            .cloned();
        let composer_item = QueuedMessage {
            id: 0,
            text: textarea_text,
            references: draft_payload.references.clone(),
            annotations: draft_payload.annotations.clone(),
            images: draft_payload.images.clone(),
            files: draft_payload.files.clone(),
            confirmed_slash: confirmed_slash.clone(),
        };
        let has_composer_input = !composer_item.is_empty();
        let has_queued = !self.queued_messages.is_empty_for(&thread_key);
        let is_running = self.is_active_thread_running_for_queue();

        if !has_queued && !has_composer_input {
            return;
        }
        if !has_queued && !is_running {
            self.submit_composer(window, cx);
            return;
        }

        let is_remote = self.store.active_remote_thread.is_some();
        if is_remote && !draft_payload.images.is_empty() {
            self.last_core_error = Some(
                "跨电脑远端会话不支持发送图片附件，已拒绝发送（绝不丢图降级为纯文本）".to_string(),
            );
            cx.notify();
            return;
        }

        self.cold_start_ignition.interrupt();
        self.composer_menu = None;
        self.workspace_quick_menu = None;
        self.header_more_menu_open = false;
        self.slash_menu_manual_open = false;
        self.slash_menu_dismissed_text = None;
        self.mention_menu_manual_open = false;
        self.mention_menu_dismissed_text = None;
        self.mention_menu_selected_index = 0;
        self.thread_context_menu = None;
        self.annotation_popover = None;
        self.flush_pending_draft_save();

        let queued_batch = self.queued_messages.take_all(&thread_key);
        let mut combined_items = queued_batch.clone();
        if has_composer_input {
            combined_items.push(composer_item);
        }
        let harness = self.store.active_harness();
        let resolved = match merge_queued_messages_for_target(&combined_items, harness, is_remote) {
            Ok(Some(resolved)) => resolved,
            Ok(None) => {
                self.queued_messages
                    .restore_front_batch(&thread_key, queued_batch);
                self.sync_composer_placeholder(window, cx);
                cx.notify();
                return;
            }
            Err(msg) => {
                self.queued_messages
                    .restore_front_batch(&thread_key, queued_batch);
                self.last_core_error = Some(msg.to_string());
                self.show_toast(crate::theme::ToastTone::Error, msg, cx);
                self.sync_composer_placeholder(window, cx);
                cx.notify();
                return;
            }
        };

        let dispatch_res = if let Some(remote) = self.store.active_remote_thread.clone() {
            self.dispatch_resolved_to_remote_thread(
                remote.host_id,
                remote.summary.thread_id,
                remote.shared_workspace_id,
                thread_key.clone(),
                resolved,
                cx,
            )
        } else {
            self.dispatch_resolved_to_local_thread(&thread_key, resolved, cx)
        };

        if dispatch_res.is_ok() {
            if has_composer_input {
                let ver = self.store.draft_version_for(Some(&thread_key));
                let _ = self
                    .store
                    .clear_draft_if_version_matches(Some(&thread_key), ver);
                self.confirmed_slash_commands
                    .remove(&Some(thread_key.clone()));
                if self.core_handle.is_some() {
                    let cleared = self.store.draft_payload_for(Some(&thread_key));
                    self.dispatch_core_command(UiCommand::SaveDraft { payload: cleared });
                }
                self.prune_unused_draft_thumbnails(cx);
                self.composer_textarea
                    .update(cx, |textarea, cx| textarea.set_value("", window, cx));
            }
        } else {
            self.queued_messages
                .restore_front_batch(&thread_key, queued_batch);
        }
        self.sync_composer_placeholder(window, cx);
        cx.notify();
    }

    /// Pops and dispatches the front queued message for local `thread_id` after its turn completes
    /// normally (`WO-014`).
    pub(super) fn try_auto_dequeue_next_local(
        &mut self,
        thread_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(harness) = self
            .store
            .threads
            .iter()
            .find(|t| t.id == thread_id)
            .map(|t| t.harness)
        else {
            return false;
        };
        let Some(item) = self.queued_messages.pop_front(thread_id) else {
            return false;
        };
        let Some(resolved) = merge_queued_messages_for_steer(std::slice::from_ref(&item), harness)
        else {
            self.sync_composer_placeholder(window, cx);
            return false;
        };
        if self
            .dispatch_resolved_to_local_thread(thread_id, resolved, cx)
            .is_err()
        {
            self.queued_messages.push_front(thread_id, item);
            self.sync_composer_placeholder(window, cx);
            return false;
        }
        self.sync_composer_placeholder(window, cx);
        true
    }

    /// Pops and dispatches the front queued message for the currently open remote thread after its
    /// turn completes normally (`WO-014`).
    pub(super) fn try_auto_dequeue_next_remote(
        &mut self,
        host_id: &str,
        thread_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(remote) = self.store.active_remote_thread.clone() else {
            return false;
        };
        if remote.host_id != host_id || remote.summary.thread_id != thread_id {
            return false;
        }
        let draft_key = remote.draft_key();
        let Some(item) = self.queued_messages.pop_front(&draft_key) else {
            return false;
        };
        let resolved = match merge_queued_messages_for_target(
            std::slice::from_ref(&item),
            remote.summary.harness,
            true,
        ) {
            Ok(Some(resolved)) => resolved,
            Ok(None) => {
                self.sync_composer_placeholder(window, cx);
                return false;
            }
            Err(msg) => {
                self.queued_messages.push_front(&draft_key, item);
                self.last_core_error = Some(msg.to_string());
                self.show_toast(crate::theme::ToastTone::Error, msg, cx);
                self.sync_composer_placeholder(window, cx);
                return false;
            }
        };
        if self
            .dispatch_resolved_to_remote_thread(
                remote.host_id,
                remote.summary.thread_id,
                remote.shared_workspace_id,
                draft_key.clone(),
                resolved,
                cx,
            )
            .is_err()
        {
            self.queued_messages.push_front(&draft_key, item);
            self.sync_composer_placeholder(window, cx);
            return false;
        }
        self.sync_composer_placeholder(window, cx);
        true
    }

    fn dispatch_resolved_to_local_thread(
        &mut self,
        thread_id: &str,
        resolved: ResolvedQueuedSubmission,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.reject_stale_annotations(thread_id, &resolved.annotations, cx)?;
        let Some(thread) = self
            .store
            .threads
            .iter()
            .find(|t| t.id == thread_id)
            .cloned()
        else {
            return Err("目标会话不存在".to_string());
        };
        if self.core_handle.is_some() {
            let origin = SubmitOrigin::User {
                draft_key: format!("{QUEUED_SUBMIT_ORIGIN_PREFIX}{thread_id}"),
                draft_version: 0,
            };
            let is_active = self.store.active_thread_id.as_deref() == Some(thread_id);
            let model_id = if is_active {
                Some(self.store.selected_model_id.clone())
            } else {
                thread
                    .model_id
                    .clone()
                    .or_else(|| Some(self.store.selected_model_id.clone()))
            };
            let thinking_level = if is_active {
                Some(self.store.thinking_level)
            } else {
                thread.thinking_level.or(Some(self.store.thinking_level))
            };
            let cmd = if !resolved.images.is_empty() {
                UiCommand::SubmitMediaPrompt {
                    workspace_id: thread.workspace_id,
                    thread_id: Some(thread_id.to_string()),
                    content: resolved.content,
                    harness: thread.harness,
                    model_id,
                    thinking_level,
                    origin,
                    references: resolved.references,
                    annotations: resolved.annotations,
                    images: resolved.images,
                }
            } else if resolved.annotations.is_empty() {
                UiCommand::SubmitPrompt {
                    workspace_id: thread.workspace_id,
                    thread_id: Some(thread_id.to_string()),
                    content: resolved.content,
                    harness: thread.harness,
                    model_id,
                    thinking_level,
                    origin,
                    references: resolved.references,
                }
            } else {
                UiCommand::SubmitAnnotatedPrompt {
                    workspace_id: thread.workspace_id,
                    thread_id: Some(thread_id.to_string()),
                    content: resolved.content,
                    harness: thread.harness,
                    model_id,
                    thinking_level,
                    origin,
                    references: resolved.references,
                    annotations: resolved.annotations,
                }
            };
            self.try_dispatch_core_command(cmd)?;
            let now = Instant::now();
            let reduced = cx.reduce_motion();
            self.button_sweep.trigger(
                crate::theme::motion::BottomEdgeSweepState::COMPOSER_SEND_KEY,
                now,
                reduced,
            );
            return Ok(());
        }

        let Some(appended_idx) =
            apply_queued_message_to_store_in_memory(&mut self.store, thread_id, resolved)
        else {
            return Err("无法向目标会话写入消息".to_string());
        };
        if self.store.active_thread_id.as_deref() == Some(thread_id) {
            self.transcript.on_user_message_appended(appended_idx);
        }
        let now = Instant::now();
        let reduced = cx.reduce_motion();
        self.button_sweep.trigger(
            crate::theme::motion::BottomEdgeSweepState::COMPOSER_SEND_KEY,
            now,
            reduced,
        );
        self.turn_start_sweep.trigger(thread_id, now, reduced);
        Ok(())
    }

    fn dispatch_resolved_to_remote_thread(
        &mut self,
        host_id: String,
        thread_id: String,
        shared_workspace_id: String,
        draft_key: String,
        resolved: ResolvedQueuedSubmission,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.reject_stale_annotations(&draft_key, &resolved.annotations, cx)?;
        if !resolved.images.is_empty() {
            let msg =
                "跨电脑远端会话不支持发送图片附件，已拒绝发送（绝不丢图降级为纯文本）".to_string();
            self.last_core_error = Some(msg.clone());
            return Err(msg);
        }
        if self.core_handle.is_some() {
            let queued_draft_key = format!("{QUEUED_SUBMIT_ORIGIN_PREFIX}{draft_key}");
            let cmd = if resolved.annotations.is_empty() {
                UiCommand::SendRemoteThreadPrompt {
                    host_id,
                    thread_id,
                    shared_workspace_id: Some(shared_workspace_id),
                    content: resolved.content,
                    references: resolved.references,
                    draft_key: queued_draft_key,
                    draft_version: 0,
                }
            } else {
                UiCommand::SendRemoteAnnotatedPrompt {
                    host_id,
                    thread_id,
                    shared_workspace_id: Some(shared_workspace_id),
                    content: resolved.content,
                    references: resolved.references,
                    annotations: resolved.annotations,
                    draft_key: queued_draft_key,
                    draft_version: 0,
                }
            };
            self.try_dispatch_core_command(cmd)?;
            self.button_sweep.trigger(
                crate::theme::motion::BottomEdgeSweepState::COMPOSER_SEND_KEY,
                Instant::now(),
                cx.reduce_motion(),
            );
        }
        Ok(())
    }

    fn sync_editor_contents(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let snapshot = self.composer_textarea.read(cx);
        if snapshot.is_composing() {
            return;
        }
        let first_sync = self.queued_messages.editor_owner.is_none();
        let owner = self.editor_key();
        let restore = self
            .queued_messages
            .switch_editor(owner, snapshot.selections());
        let key = self.store.active_composer_draft_key();
        let draft = self.store.draft_for(key.as_deref());
        // Even equal strings need an undo boundary when the editor changes owner.
        if restore.is_some() || snapshot.value().as_ref() != draft {
            let sync_rows = if self.last_composer_max_rows >= 2 {
                self.last_composer_max_rows.clamp(2, 6)
            } else {
                6
            };
            self.composer_textarea.update(cx, |input, cx| {
                if first_sync {
                    input.set_auto_grow(2, sync_rows, cx);
                }
                input.set_value(draft.to_string(), window, cx);
                if let Some(selection) = restore.filter(|ranges| !ranges.is_empty()) {
                    input.set_selections(selection, cx);
                } else {
                    input.set_selected_range(draft.len()..draft.len(), cx);
                }
            });
        }
    }

    pub(super) fn sync_composer_from_store_draft(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.slash_menu_manual_open = false;
        self.slash_menu_dismissed_text = None;
        self.slash_menu_selected_index = 0;
        self.mention_menu_manual_open = false;
        self.mention_menu_dismissed_text = None;
        self.mention_menu_selected_index = 0;
        self.sync_editor_contents(window, cx);
        self.sync_composer_placeholder(window, cx);
    }

    pub(super) fn compute_slash_overlay_state(
        &mut self,
        cx: &Context<Self>,
    ) -> SlashMenuOverlayState {
        if self.palette.open
            || self.slash_template_modal_open
            || self.peer_manager_open
            || self.composer_menu.is_some()
        {
            return SlashMenuOverlayState::default();
        }
        let snapshot = self.composer_textarea.read(cx);
        let text = snapshot.value().to_string();
        let cursor = snapshot.cursor();
        let trigger = detect_slash_trigger(&text, cursor);

        let (open, query) = if let Some(ref tr) = trigger {
            let dismissed = self.slash_menu_dismissed_text.as_deref() == Some(text.as_str());
            if dismissed && !self.slash_menu_manual_open {
                (false, String::new())
            } else {
                (true, tr.query.clone())
            }
        } else if self.slash_menu_manual_open {
            (true, String::new())
        } else {
            (false, String::new())
        };

        if !open {
            return SlashMenuOverlayState::default();
        }

        let skills: &[SlashSkillEntry] = if self.store.active_remote_thread.is_none() {
            &self.slash_discovered_skills
        } else {
            &[]
        };
        let is_scanning_skills =
            self.store.active_remote_thread.is_none() && self.slash_skills_scan_in_flight;
        let projection = self.store.build_unified_slash_menu_projection(
            &query,
            skills,
            is_scanning_skills,
            self.slash_folded_expanded,
        );
        let items = projection.selectable_items();
        let total = items.len();
        if total == 0 {
            self.slash_menu_selected_index = 0;
            self.slash_selected_key = None;
        } else {
            if let Some(ref key) = self.slash_selected_key
                && let Some(pos) = items.iter().position(|it| slash_item_key(it) == *key)
            {
                self.slash_menu_selected_index = pos;
            } else if self.slash_menu_selected_index >= total {
                self.slash_menu_selected_index = total - 1;
            }
            self.slash_selected_key = items.get(self.slash_menu_selected_index).map(slash_item_key);
        }
        SlashMenuOverlayState {
            open: true,
            projection,
            selected_index: self.slash_menu_selected_index,
            scroll_handle: self.slash_menu_scroll.clone(),
            scroll_to_selected: self.slash_menu_scroll_to_selected,
        }
    }

    pub(super) fn is_slash_menu_open(&mut self, cx: &Context<Self>) -> bool {
        self.compute_slash_overlay_state(cx).open
    }

    pub(super) fn dismiss_slash_menu(&mut self, cx: &mut Context<Self>) {
        self.slash_menu_manual_open = false;
        let text = self.composer_textarea.read(cx).value().to_string();
        self.slash_menu_dismissed_text = Some(text);
        cx.notify();
    }

    pub fn toggle_slash_menu_manual(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.composer_menu = None;
        self.workspace_quick_menu = None;
        self.header_more_menu_open = false;
        self.mention_menu_manual_open = false;
        if self.slash_menu_manual_open {
            self.slash_menu_manual_open = false;
        } else {
            self.slash_menu_dismissed_text = None;
            self.slash_menu_manual_open = true;
            self.slash_menu_selected_index = 0;
            // Re-scan installed skills off the UI thread & read SQLite workspace cache on demand
            // (strictly zero `agy.EXE` spawn!).
            self.slash_skills_scanned_key = None;
            self.slash_agy_cache_loaded_ws = None;
            self.ensure_slash_sources_loaded(cx);
            self.composer_textarea
                .update(cx, |ta, cx| ta.focus(window, cx));
        }
        cx.notify();
    }

    /// Ensures installed workspace/user `SKILL.md` entries (scanned off the UI thread) and
    /// cached workspace `agy` commands (zero `agy.EXE` spawn) are loaded for `/` completion (`WO-009`).
    pub(super) fn ensure_slash_sources_loaded(&mut self, cx: &mut Context<Self>) {
        if self.store.is_remote_composer_target() {
            return;
        }
        let workspace_root = self
            .store
            .active_thread_workspace()
            .map(|w| w.path.trim().to_string())
            .filter(|p| !p.is_empty());

        if self.slash_skills_scanned_key.as_ref() != Some(&workspace_root) {
            self.slash_skills_scanned_key = Some(workspace_root.clone());
            self.slash_scan_gen = self.slash_scan_gen.saturating_add(1);
            let scan_gen = self.slash_scan_gen;
            self.slash_discovered_skills.clear();
            self.slash_skills_scan_in_flight = true;
            let root_for_scan = workspace_root.as_ref().map(PathBuf::from);
            let expected_key = workspace_root;
            self.slash_skills_scan_task = Some(cx.spawn(async move |weak, cx| {
                let skills = cx
                    .background_executor()
                    .spawn(async move { scan_installed_skills(root_for_scan.as_deref()) })
                    .await;
                let _ = weak.update(cx, |this, cx| {
                    if this.slash_scan_gen == scan_gen
                        && this.slash_skills_scanned_key.as_ref() == Some(&expected_key)
                    {
                        this.slash_discovered_skills = skills;
                        this.slash_skills_scan_in_flight = false;
                        this.slash_skills_scan_task = None;
                        cx.notify();
                    }
                });
            }));
        }

        if self.core_handle.is_some() && self.store.active_harness() == HarnessKind::Agy {
            let ws_id = self
                .store
                .active_thread_workspace()
                .map(|w| w.id.clone())
                .unwrap_or_else(|| self.store.active_workspace_id.clone());
            if !ws_id.trim().is_empty()
                && self.slash_agy_cache_loaded_ws.as_deref() != Some(ws_id.as_str())
            {
                self.slash_agy_cache_loaded_ws = Some(ws_id.clone());
                self.dispatch_core_command(UiCommand::LoadWorkspaceAgyCommands {
                    workspace_id: ws_id,
                });
            }
        }
    }

    pub fn toggle_slash_folded_section(&mut self, cx: &mut Context<Self>) {
        self.slash_folded_expanded = !self.slash_folded_expanded;
        cx.notify();
    }

    /// Ensures workspace file paths (scanned off the UI thread) and historical pinned messages
    /// are asynchronously loaded for the `@` completion popover (`V3-15`).
    pub(super) fn ensure_mention_sources_loaded(&mut self, cx: &mut Context<Self>) {
        let workspace_root = if self.store.active_remote_thread.is_none() {
            self.store
                .active_thread_workspace()
                .map(|w| w.path.trim().to_string())
                .filter(|p| !p.is_empty())
        } else {
            None
        };

        if let Some(root) = workspace_root {
            if self.mention_scanned_workspace_root.as_deref() != Some(root.as_str()) {
                self.mention_scanned_workspace_root = Some(root.clone());
                self.mention_scan_gen = self.mention_scan_gen.saturating_add(1);
                let scan_gen = self.mention_scan_gen;
                self.mention_scanned_files.clear();
                self.mention_files_truncated = false;
                self.mention_file_scan_in_flight = true;
                let root_for_scan = PathBuf::from(&root);
                let expected_root = root;
                self.mention_file_scan_task = Some(cx.spawn(async move |weak, cx| {
                    let scan = cx
                        .background_executor()
                        .spawn(async move {
                            scan_workspace_files(&root_for_scan, DEFAULT_MAX_WORKSPACE_SCAN_FILES)
                        })
                        .await;
                    let _ = weak.update(cx, |this, cx| {
                        if this.mention_scan_gen == scan_gen
                            && this.mention_scanned_workspace_root.as_deref()
                                == Some(expected_root.as_str())
                        {
                            this.mention_scanned_files = scan.files;
                            this.mention_files_truncated = scan.truncated;
                            this.mention_file_scan_in_flight = false;
                            this.mention_file_scan_task = None;
                            cx.notify();
                        }
                    });
                }));
            }
        } else if self.mention_scanned_workspace_root.is_some() {
            self.mention_scanned_workspace_root = None;
            self.mention_scan_gen = self.mention_scan_gen.saturating_add(1);
            self.mention_scanned_files.clear();
            self.mention_files_truncated = false;
            self.mention_file_scan_in_flight = false;
            self.mention_file_scan_task = None;
        }

        if self.core_handle.is_some() {
            let ws_id = self.store.active_workspace_id.clone();
            let active_tid = self
                .store
                .active_thread_id
                .clone()
                .filter(|tid| !WorkbenchStore::is_optimistic_thread_id(tid));
            let key = (ws_id.clone(), active_tid.clone());
            if self.mention_pinned_loaded_key.as_ref() != Some(&key) {
                self.mention_pinned_loaded_key = Some(key);
                self.dispatch_core_command(UiCommand::LoadMentionPinnedMessages {
                    workspace_id: (!ws_id.trim().is_empty()).then_some(ws_id),
                    active_thread_id: active_tid,
                    limit: 32,
                });
            }
        }
    }

    pub(super) fn compute_mention_overlay_state(
        &mut self,
        cx: &Context<Self>,
    ) -> MentionMenuOverlayState {
        if self.palette.open
            || self.slash_template_modal_open
            || self.peer_manager_open
            || self.composer_menu.is_some()
        {
            return MentionMenuOverlayState::default();
        }
        let snapshot = self.composer_textarea.read(cx);
        let text = snapshot.value().to_string();
        let cursor = snapshot.cursor();
        let trigger = detect_mention_trigger(&text, cursor);

        let (open, query) = if let Some(ref tr) = trigger {
            let dismissed = self.mention_menu_dismissed_text.as_deref() == Some(text.as_str());
            if dismissed && !self.mention_menu_manual_open {
                (false, String::new())
            } else {
                (true, tr.query.clone())
            }
        } else if self.mention_menu_manual_open {
            (true, String::new())
        } else {
            (false, String::new())
        };

        if !open {
            return MentionMenuOverlayState::default();
        }

        let files: &[String] = if self.store.active_remote_thread.is_none() {
            &self.mention_scanned_files
        } else {
            &[]
        };
        let is_scanning =
            self.store.active_remote_thread.is_none() && self.mention_file_scan_in_flight;
        let truncated = self.store.active_remote_thread.is_none() && self.mention_files_truncated;
        let projection =
            self.store
                .build_mention_menu_projection(&query, files, is_scanning, truncated);
        let items = projection.selectable_items();
        let total = items.len();
        if total == 0 {
            self.mention_menu_selected_index = 0;
            self.mention_selected_key = None;
        } else {
            if let Some(ref key) = self.mention_selected_key
                && let Some(pos) = items.iter().position(|it| mention_item_key(it) == *key)
            {
                self.mention_menu_selected_index = pos;
            } else if self.mention_menu_selected_index >= total {
                self.mention_menu_selected_index = total - 1;
            }
            self.mention_selected_key = items
                .get(self.mention_menu_selected_index)
                .map(mention_item_key);
        }
        MentionMenuOverlayState {
            open: true,
            projection,
            selected_index: self.mention_menu_selected_index,
            scroll_handle: self.mention_menu_scroll.clone(),
            scroll_to_selected: self.mention_menu_scroll_to_selected,
        }
    }

    pub(super) fn is_mention_menu_open(&mut self, cx: &Context<Self>) -> bool {
        self.compute_mention_overlay_state(cx).open
    }

    pub(super) fn dismiss_mention_menu(&mut self, cx: &mut Context<Self>) {
        self.mention_menu_manual_open = false;
        let text = self.composer_textarea.read(cx).value().to_string();
        self.mention_menu_dismissed_text = Some(text);
        cx.notify();
    }

    pub fn toggle_mention_menu_manual(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.composer_menu = None;
        self.workspace_quick_menu = None;
        self.header_more_menu_open = false;
        self.slash_menu_manual_open = false;
        if self.mention_menu_manual_open {
            self.mention_menu_manual_open = false;
        } else {
            self.mention_menu_dismissed_text = None;
            self.mention_menu_manual_open = true;
            self.mention_menu_selected_index = 0;
            self.ensure_mention_sources_loaded(cx);
            self.composer_textarea
                .update(cx, |ta, cx| ta.focus(window, cx));
        }
        cx.notify();
    }

    pub fn select_mention_menu_index(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Strict Microsoft Pinyin IME guard: NEVER mutate textarea while composing!
        if self.composer_textarea.read(cx).is_composing() {
            return;
        }
        let overlay = self.compute_mention_overlay_state(cx);
        let items = overlay.projection.selectable_items();
        let Some(item) = items.get(idx).cloned() else {
            return;
        };

        let snapshot = self.composer_textarea.read(cx);
        let current_text = snapshot.value().to_string();
        let cursor = snapshot.cursor();
        let trigger = detect_mention_trigger(&current_text, cursor);
        let active_key = self.store.active_composer_draft_key();

        let (new_text, attached_ref): (String, Option<ThreadReference>) = match item {
            MentionMenuItem::File { relative_path } => {
                // Strictly insert ONLY the lightweight relative-path hint (NEVER embed file content).
                let inserted = format_file_mention_token(&relative_path);
                let updated = if let Some(ref tr) = trigger {
                    replace_mention_trigger(&current_text, tr, &inserted).0
                } else if current_text.is_empty() || current_text.ends_with(char::is_whitespace) {
                    format!("{current_text}{inserted}")
                } else {
                    format!("{current_text} {inserted}")
                };
                (updated, None)
            }
            MentionMenuItem::Thread(cand) => {
                // Reuse existing lightweight ThreadReference chip bound to draft_version.
                let updated = if let Some(ref tr) = trigger {
                    remove_mention_trigger(&current_text, tr).0
                } else {
                    current_text.clone()
                };
                (updated, Some(cand.reference))
            }
            MentionMenuItem::PinnedMessage(cand) => {
                // Insert compact `@msg:<thread_short>#<item_seq>` anchor AND attach pinned chip.
                let inserted = format!("{} ", cand.anchor_token());
                let updated = if let Some(ref tr) = trigger {
                    replace_mention_trigger(&current_text, tr, &inserted).0
                } else if current_text.is_empty() || current_text.ends_with(char::is_whitespace) {
                    format!("{current_text}{inserted}")
                } else {
                    format!("{current_text} {inserted}")
                };
                (updated, Some(cand.to_pinned_reference()))
            }
        };

        self.mention_menu_manual_open = false;
        self.mention_menu_dismissed_text = Some(new_text.clone());
        self.mention_menu_selected_index = 0;

        let mut draft_payload: Option<DraftPayload> = None;
        if new_text != current_text {
            draft_payload = Some(
                self.store
                    .set_draft_text(active_key.as_deref(), new_text.clone()),
            );
        }
        if let Some(reference) = attached_ref
            && let Some(payload) = self
                .store
                .attach_draft_reference(active_key.as_deref(), reference)
        {
            draft_payload = Some(payload);
        }
        if let Some(payload) = draft_payload
            && self.core_handle.is_some()
        {
            self.schedule_draft_save(payload, cx);
        }
        if new_text != current_text {
            self.composer_textarea.update(cx, |textarea, cx| {
                textarea.set_value(new_text, window, cx);
                textarea.focus(window, cx);
            });
        } else {
            self.composer_textarea
                .update(cx, |textarea, cx| textarea.focus(window, cx));
        }
        cx.notify();
    }

    pub(super) fn can_intercept_composer_autocomplete(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> bool {
        if self.slash_template_modal_open || self.peer_manager_open {
            return false;
        }
        let textarea_read = self.composer_textarea.read(cx);
        textarea_read.focus_handle(cx).is_focused(window) && !textarea_read.is_composing()
    }

    fn apply_autocomplete_key_action(
        &mut self,
        key: &str,
        shift_held: bool,
        ctrl_or_alt_held: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.can_intercept_composer_autocomplete(window, cx) {
            return false;
        }
        let mention_overlay = self.compute_mention_overlay_state(cx);
        if mention_overlay.open {
            let items = mention_overlay.projection.selectable_items();
            let selectable_len = items.len();
            // D4: When menu is open, plain Enter with 0 candidates AND Ctrl/Cmd+Enter (even with
            // candidates or 0 candidates) are consumed so unfinished `@` triggers never submit or queue.
            if !shift_held
                && key.eq_ignore_ascii_case("enter")
                && (selectable_len == 0 || ctrl_or_alt_held)
            {
                return true;
            }
            match decide_mention_key_action(
                true,
                false,
                selectable_len > 0,
                key,
                shift_held,
                ctrl_or_alt_held,
            ) {
                MentionKeyAction::PassThrough => return false,
                MentionKeyAction::MovePrev => {
                    self.mention_menu_selected_index =
                        step_wrapped_index(self.mention_menu_selected_index, selectable_len, -1);
                    self.mention_selected_key = items
                        .get(self.mention_menu_selected_index)
                        .map(mention_item_key);
                    self.mention_menu_scroll_to_selected = true;
                    cx.notify();
                    return true;
                }
                MentionKeyAction::MoveNext => {
                    self.mention_menu_selected_index =
                        step_wrapped_index(self.mention_menu_selected_index, selectable_len, 1);
                    self.mention_selected_key = items
                        .get(self.mention_menu_selected_index)
                        .map(mention_item_key);
                    self.mention_menu_scroll_to_selected = true;
                    cx.notify();
                    return true;
                }
                MentionKeyAction::AcceptSelected => {
                    self.select_mention_menu_index(mention_overlay.selected_index, window, cx);
                    return true;
                }
                MentionKeyAction::Dismiss => {
                    self.dismiss_mention_menu(cx);
                    return true;
                }
            }
        }
        let slash_overlay = self.compute_slash_overlay_state(cx);
        if slash_overlay.open {
            let items = slash_overlay.projection.selectable_items();
            let selectable_len = items.len();
            // D4: Consume Enter with 0 candidates AND Ctrl/Cmd+Enter while `/` menu is open.
            if !shift_held
                && key.eq_ignore_ascii_case("enter")
                && (selectable_len == 0 || ctrl_or_alt_held)
            {
                return true;
            }
            match decide_slash_key_action(
                true,
                false,
                selectable_len > 0,
                key,
                shift_held,
                ctrl_or_alt_held,
            ) {
                SlashKeyAction::PassThrough => return false,
                SlashKeyAction::MovePrev => {
                    self.slash_menu_selected_index =
                        step_wrapped_index(self.slash_menu_selected_index, selectable_len, -1);
                    self.slash_selected_key =
                        items.get(self.slash_menu_selected_index).map(slash_item_key);
                    self.slash_menu_scroll_to_selected = true;
                    cx.notify();
                    return true;
                }
                SlashKeyAction::MoveNext => {
                    self.slash_menu_selected_index =
                        step_wrapped_index(self.slash_menu_selected_index, selectable_len, 1);
                    self.slash_selected_key =
                        items.get(self.slash_menu_selected_index).map(slash_item_key);
                    self.slash_menu_scroll_to_selected = true;
                    cx.notify();
                    return true;
                }
                SlashKeyAction::AcceptSelected => {
                    self.select_slash_menu_index(slash_overlay.selected_index, window, cx);
                    return true;
                }
                SlashKeyAction::Dismiss => {
                    self.dismiss_slash_menu(cx);
                    return true;
                }
            }
        }
        false
    }

    pub(super) fn on_shell_capture_move_up(
        &mut self,
        _: &MoveUp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.palette.open {
            if !self.palette_input.read(cx).is_composing() && self.palette.active_item_count() > 0 {
                self.palette.step_selection(-1);
                cx.stop_propagation();
                cx.notify();
            }
            return;
        }
        if self.apply_autocomplete_key_action("up", false, false, window, cx) {
            cx.stop_propagation();
        }
    }

    pub(super) fn on_shell_capture_move_down(
        &mut self,
        _: &MoveDown,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.palette.open {
            if !self.palette_input.read(cx).is_composing() && self.palette.active_item_count() > 0 {
                self.palette.step_selection(1);
                cx.stop_propagation();
                cx.notify();
            }
            return;
        }
        if self.apply_autocomplete_key_action("down", false, false, window, cx) {
            cx.stop_propagation();
        }
    }

    pub(super) fn on_shell_capture_indent_inline(
        &mut self,
        _: &IndentInline,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.palette.open {
            if !self.is_any_input_composing(cx) {
                self.cycle_palette_scope(false, window, cx);
                cx.stop_propagation();
            }
            return;
        }
        if self.apply_autocomplete_key_action("tab", false, false, window, cx) {
            cx.stop_propagation();
        }
    }

    pub(super) fn on_shell_capture_enter(
        &mut self,
        action: &Enter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_lightbox_open(cx) || self.import_sessions.open {
            cx.stop_propagation();
            return;
        }
        if self.palette.open {
            if !self.palette_input.read(cx).is_composing()
                && !action.shift
                && !action.secondary
                && self.palette.active_item_count() > 0
            {
                self.accept_palette_row(window, cx);
                cx.stop_propagation();
            }
            return;
        }
        // F1/D3/D5: Self-clear an empty Tray menu first so deleting the last chip never traps Enter;
        // while any visible Composer picker popover is open, Enter must never submit the draft.
        self.close_empty_tray_menu_if_needed();
        self.close_unsupported_usage_quota_popover_if_needed();
        if self.composer_menu.is_some() && !self.is_any_input_composing(cx) {
            cx.stop_propagation();
            return;
        }
        if self.apply_autocomplete_key_action("enter", action.shift, action.secondary, window, cx) {
            cx.stop_propagation();
        }
    }

    pub(super) fn on_shell_capture_escape(
        &mut self,
        _: &Escape,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_any_input_composing(cx) {
            return;
        }
        if self.is_lightbox_open(cx) {
            self.close_lightbox_with_focus_restore(window, cx);
            cx.stop_propagation();
            return;
        }
        if self.import_sessions.open {
            if !self.import_sessions.importing {
                self.close_import_sessions_modal(true, window, cx);
            }
            cx.stop_propagation();
            return;
        }
        if self.palette.open {
            self.close_command_palette(true, window, cx);
            cx.stop_propagation();
            return;
        }
        if self.apply_autocomplete_key_action("escape", false, false, window, cx) {
            cx.stop_propagation();
            return;
        }
        if self.composer_menu.take().is_some() {
            self.composer_textarea
                .update(cx, |ta, cx| ta.focus(window, cx));
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if self.pending_slash_template_delete_confirm.take().is_some() {
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if self.slash_template_modal_open {
            self.close_slash_template_manager(cx);
            cx.stop_propagation();
            return;
        }
        if self.peer_manager_open {
            self.close_peer_manager_modal(cx);
            cx.stop_propagation();
            return;
        }
        if self.annotation_popover.take().is_some() {
            cx.stop_propagation();
            cx.notify();
        }
    }

    pub(super) fn on_shell_capture_backspace(
        &mut self,
        _: &Backspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_intercept_composer_autocomplete(window, cx) {
            return;
        }
        let snapshot = self.composer_textarea.read(cx);
        if should_clear_confirmed_slash_on_backspace(
            snapshot.cursor(),
            snapshot.selected_range().is_empty(),
            self.active_confirmed_slash_command().is_some(),
        ) {
            self.clear_active_confirmed_slash_command(window, cx);
            cx.stop_propagation();
        }
    }

    pub(super) fn on_shell_capture_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.cold_start_ignition.interrupt() {
            cx.notify();
        }
        // Strict Chinese IME guard: NEVER intercept keys while any input is composing!
        if self.is_any_input_composing(cx) {
            return;
        }
        let mods = &event.keystroke.modifiers;

        // F1/D5 + WO-013: While either the image Lightbox or table Lightbox is open, trap Escape
        // (close + restore focus), F6/Shift+F6, Enter, and global shell shortcuts; allow Ctrl/Cmd+C
        // selection copy while the table Lightbox is active.
        if self.is_lightbox_open(cx) {
            if event.keystroke.key.eq_ignore_ascii_case("escape") {
                self.close_lightbox_with_focus_restore(window, cx);
                cx.stop_propagation();
                return;
            }
            if self.is_table_lightbox_open(cx)
                && (mods.control || mods.platform)
                && !mods.alt
                && !mods.shift
                && event.keystroke.key.eq_ignore_ascii_case("c")
                && gpui_base::TextSelection::has_selection(window, cx)
            {
                let selected = gpui_base::TextSelection::selected_text(window, cx);
                if !selected.is_empty() {
                    cx.write_to_clipboard(ClipboardItem::new_string(selected));
                    self.show_toast(crate::theme::ToastTone::Success, "已复制所选文本", cx);
                    cx.stop_propagation();
                    return;
                }
            }
            if event.keystroke.key.eq_ignore_ascii_case("f6")
                || event.keystroke.key.eq_ignore_ascii_case("enter")
                || mods.control
                || mods.platform
                || mods.alt
            {
                cx.stop_propagation();
            }
            return;
        }

        // R-073 N1 + 005 F1: Single-point global shortcut dispatch in capture phase so template/modal/
        // overlay guards cannot be bypassed via bubble phase (`on_shell_key_down`).
        let diff_editor_open = self
            .store
            .active_thread_id
            .as_deref()
            .is_some_and(|tid| self.right_files.panel.editors.contains_key(tid));
        let guard = ShellShortcutGuard {
            is_composing: false,
            slash_template_modal_open: self.slash_template_modal_open,
            peer_manager_open: self.peer_manager_open,
            dangerous_confirm_open: self.pending_slash_template_delete_confirm.is_some(),
            palette_open: self.palette.open,
            annotation_popover_open: self.annotation_popover.is_some(),
            rename_modal_open: self.rename_thread_modal.is_some(),
            archive_confirm_open: self.archive_thread_confirm.is_some(),
            runtime_monitor_open: self.runtime_monitor_open,
            import_sessions_open: self.import_sessions.open,
            editing_user_message: self.editing_user_message.is_some(),
            diff_editor_open,
        };
        // WO-026: Keyboard navigation for open ChildDropdown (`↑ / ↓ / Enter / Esc`).
        if matches!(
            self.session_tab_menu,
            Some(super::session_tabs::SessionTabMenuState::ChildDropdown { .. })
        ) && !guard.is_composing
        {
            match event.keystroke.key.as_str() {
                "up" => {
                    self.step_session_tab_child_dropdown(-1, cx);
                    cx.stop_propagation();
                    return;
                }
                "down" => {
                    self.step_session_tab_child_dropdown(1, cx);
                    cx.stop_propagation();
                    return;
                }
                "enter" => {
                    self.accept_session_tab_child_dropdown(window, cx);
                    cx.stop_propagation();
                    return;
                }
                "escape" => {
                    self.dismiss_session_tab_menu(cx);
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }
        // WO-026: Top Session Tabs keyboard shortcuts (`Ctrl+Tab`, `Ctrl+Shift+Tab`, `Ctrl+1..9`,
        // and `Ctrl+Shift+T` when composer is unfocused so composer's Thinking picker stays intact).
        if !guard.is_composing
            && !self.has_blocking_modal_overlay(cx)
            && !self.palette.open
            && !self.editing_user_message.is_some()
            && !diff_editor_open
            && crate::theme::current_ui_preferences(cx).session_nav_mode
                == crate::theme::SessionNavMode::Tabs
            && (mods.control || mods.platform)
            && !mods.alt
        {
            let k = event.keystroke.key.as_str();
            if k.eq_ignore_ascii_case("tab") {
                self.cycle_session_tab(mods.shift, window, cx);
                cx.stop_propagation();
                return;
            }
            if !mods.shift && k.len() == 1 {
                let b = k.as_bytes()[0];
                if (b'1'..=b'9').contains(&b) {
                    self.jump_to_session_tab_shortcut((b - b'0') as usize, window, cx);
                    cx.stop_propagation();
                    return;
                }
            }
            if mods.shift
                && k.eq_ignore_ascii_case("t")
                && !self.closed_tabs_stack.is_empty()
                && !self
                    .composer_textarea
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
            {
                self.undo_last_closed_session_tab(window, cx);
                cx.stop_propagation();
                return;
            }
        }
        // F6 / Shift+F6: cycle visible shell regions (`005` / F1).
        if !mods.control
            && !mods.alt
            && !mods.platform
            && event.keystroke.key.eq_ignore_ascii_case("f6")
            && !self.has_blocking_modal_overlay(cx)
            && !self.editing_user_message.is_some()
        {
            self.cycle_shell_region_focus(mods.shift, window, cx);
            cx.stop_propagation();
            return;
        }
        match decide_global_shell_shortcut(&event.keystroke.key, mods, guard) {
            GlobalShortcutDecision::Trigger(action) => {
                cx.stop_propagation();
                match action {
                    GlobalShellShortcut::OpenSettings => {
                        if self.palette.open {
                            self.close_command_palette(false, window, cx);
                        }
                        self.open_settings(None, cx);
                    }
                    GlobalShellShortcut::ToggleCommandPalette => {
                        self.toggle_command_palette(window, cx);
                    }
                    GlobalShellShortcut::NewThread => {
                        self.start_new_thread(None, window, cx);
                    }
                    GlobalShellShortcut::OpenNewThreadMenu => {
                        let vw = f32::from(window.viewport_size().width);
                        self.layout.ensure_sidebar_visible(vw);
                        self.new_thread_menu_open = true;
                        self.add_workspace_menu_open = false;
                        self.workspace_quick_menu = None;
                        self.header_more_menu_open = false;
                        self.composer_menu = None;
                        self.thread_context_menu = None;
                        self.workspace_context_menu = None;
                        cx.notify();
                    }
                    GlobalShellShortcut::OpenLocalWorkspace => {
                        self.prompt_open_local_workspace(window, cx);
                    }
                }
                return;
            }
            GlobalShortcutDecision::Blocked => {
                cx.stop_propagation();
                return;
            }
            GlobalShortcutDecision::Ignore => {}
        }

        if self.palette.open {
            let ctrl_or_alt = mods.control || mods.alt || mods.platform;
            if !ctrl_or_alt && event.keystroke.key.eq_ignore_ascii_case("tab") {
                self.cycle_palette_scope(mods.shift, window, cx);
                cx.stop_propagation();
                return;
            }
            match super::palette::decide_palette_key_action(
                true,
                self.palette_input.read(cx).is_composing(),
                self.palette.active_item_count(),
                &event.keystroke.key,
                ctrl_or_alt,
            ) {
                super::palette::PaletteKeyAction::PassThrough => {}
                super::palette::PaletteKeyAction::MovePrev => {
                    self.palette.step_selection(-1);
                    cx.stop_propagation();
                    cx.notify();
                }
                super::palette::PaletteKeyAction::MoveNext => {
                    self.palette.step_selection(1);
                    cx.stop_propagation();
                    cx.notify();
                }
                super::palette::PaletteKeyAction::AcceptSelected => {
                    self.accept_palette_row(window, cx);
                    cx.stop_propagation();
                }
                super::palette::PaletteKeyAction::Dismiss => {
                    self.close_command_palette(true, window, cx);
                    cx.stop_propagation();
                }
            }
            return;
        }

        if self.slash_template_modal_open || self.peer_manager_open || self.is_lightbox_open(cx) {
            return;
        }
        let textarea_read = self.composer_textarea.read(cx);
        let composer_focused = textarea_read.focus_handle(cx).is_focused(window);
        if !composer_focused {
            return;
        }
        // Strict Microsoft Pinyin IME guard: NEVER intercept keys while composing!
        let is_composing = textarea_read.is_composing();
        if is_composing {
            return;
        }
        // F1/D3/D5: Self-clear an empty Tray popover before checking `composer_menu`, so an empty
        // tray never swallows Enter; while any visible picker is open, block Enter and let Esc close.
        self.close_empty_tray_menu_if_needed();
        self.close_unsupported_usage_quota_popover_if_needed();
        if self.composer_menu.is_some() {
            if event.keystroke.key.eq_ignore_ascii_case("escape") {
                self.composer_menu = None;
                self.composer_textarea
                    .update(cx, |ta, cx| ta.focus(window, cx));
                cx.stop_propagation();
                cx.notify();
                return;
            }
            if event.keystroke.key.eq_ignore_ascii_case("enter") {
                cx.stop_propagation();
                return;
            }
        }
        // Local Ctrl+V screenshot / image paste (`V3-14`): intercept only when clipboard holds
        // image content; ordinary text paste falls through untouched to Textarea.
        if (mods.control || mods.platform)
            && !mods.alt
            && !mods.shift
            && event.keystroke.key.eq_ignore_ascii_case("v")
            && self.paste_clipboard_images_into_composer(cx)
        {
            cx.stop_propagation();
            return;
        }
        // D3: Composer-focused picker shortcuts (`Mod+Shift+M/T/P/H`) open pickers without
        // mutating config or escalating permissions; unavailable pickers pass through untouched.
        if (mods.control || mods.platform)
            && mods.shift
            && !mods.alt
            && self.composer_menu.is_none()
            && !self.is_mention_menu_open(cx)
            && !self.is_slash_menu_open(cx)
        {
            let k = event.keystroke.key.as_str();
            if k.eq_ignore_ascii_case("m") {
                self.toggle_composer_menu(ComposerPopupMenu::Model, cx);
                cx.stop_propagation();
                return;
            } else if k.eq_ignore_ascii_case("t") {
                self.toggle_composer_menu(ComposerPopupMenu::Thinking, cx);
                cx.stop_propagation();
                return;
            } else if k.eq_ignore_ascii_case("p")
                && self.store.active_remote_thread.is_none()
                && self.store.active_harness() == HarnessKind::Agy
            {
                self.toggle_composer_menu(ComposerPopupMenu::AgyMode, cx);
                cx.stop_propagation();
                return;
            } else if k.eq_ignore_ascii_case("h") && self.is_new_session_draft() {
                self.toggle_composer_menu(ComposerPopupMenu::Harness, cx);
                cx.stop_propagation();
                return;
            }
        }
        let ctrl_or_alt = mods.control || mods.alt || mods.platform;

        // 1. Check `@` mention autocomplete overlay first when open.
        let mention_overlay = self.compute_mention_overlay_state(cx);
        if mention_overlay.open {
            let items = mention_overlay.projection.selectable_items();
            let selectable_len = items.len();
            if !mods.shift
                && event.keystroke.key.eq_ignore_ascii_case("enter")
                && (selectable_len == 0 || ctrl_or_alt)
            {
                cx.stop_propagation();
                return;
            }
            match decide_mention_key_action(
                mention_overlay.open,
                is_composing,
                selectable_len > 0,
                &event.keystroke.key,
                mods.shift,
                ctrl_or_alt,
            ) {
                MentionKeyAction::PassThrough => {}
                MentionKeyAction::MovePrev => {
                    if selectable_len > 0 {
                        self.mention_menu_selected_index = if self.mention_menu_selected_index == 0
                        {
                            selectable_len - 1
                        } else {
                            self.mention_menu_selected_index - 1
                        };
                        self.mention_selected_key = items
                            .get(self.mention_menu_selected_index)
                            .map(mention_item_key);
                    }
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                MentionKeyAction::MoveNext => {
                    if selectable_len > 0 {
                        self.mention_menu_selected_index =
                            (self.mention_menu_selected_index + 1) % selectable_len;
                        self.mention_selected_key = items
                            .get(self.mention_menu_selected_index)
                            .map(mention_item_key);
                    }
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                MentionKeyAction::AcceptSelected => {
                    self.select_mention_menu_index(mention_overlay.selected_index, window, cx);
                    cx.stop_propagation();
                    return;
                }
                MentionKeyAction::Dismiss => {
                    self.dismiss_mention_menu(cx);
                    cx.stop_propagation();
                    return;
                }
            }
        }

        // 2. Check unified `/` command overlay when open.
        let overlay = self.compute_slash_overlay_state(cx);
        if overlay.open {
            let items = overlay.projection.selectable_items();
            let selectable_len = items.len();
            if !mods.shift
                && event.keystroke.key.eq_ignore_ascii_case("enter")
                && (selectable_len == 0 || ctrl_or_alt)
            {
                cx.stop_propagation();
                return;
            }
            match decide_slash_key_action(
                overlay.open,
                is_composing,
                selectable_len > 0,
                &event.keystroke.key,
                mods.shift,
                ctrl_or_alt,
            ) {
                SlashKeyAction::PassThrough => {}
                SlashKeyAction::MovePrev => {
                    if selectable_len > 0 {
                        self.slash_menu_selected_index = if self.slash_menu_selected_index == 0 {
                            selectable_len - 1
                        } else {
                            self.slash_menu_selected_index - 1
                        };
                        self.slash_selected_key =
                            items.get(self.slash_menu_selected_index).map(slash_item_key);
                    }
                    cx.stop_propagation();
                    cx.notify();
                }
                SlashKeyAction::MoveNext => {
                    if selectable_len > 0 {
                        self.slash_menu_selected_index =
                            (self.slash_menu_selected_index + 1) % selectable_len;
                        self.slash_selected_key =
                            items.get(self.slash_menu_selected_index).map(slash_item_key);
                    }
                    cx.stop_propagation();
                    cx.notify();
                }
                SlashKeyAction::AcceptSelected => {
                    self.select_slash_menu_index(overlay.selected_index, window, cx);
                    cx.stop_propagation();
                }
                SlashKeyAction::Dismiss => {
                    self.dismiss_slash_menu(cx);
                    cx.stop_propagation();
                }
            }
        }
    }

    /// Inserts an editable quick-start prompt into an empty composer draft without submitting (`005` / D6).
    pub fn insert_quick_start_prompt(
        &mut self,
        prompt: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.composer_textarea.read(cx).is_composing() {
            return;
        }
        let active_key = self.store.active_composer_draft_key();
        if !self.store.draft_for(active_key.as_deref()).trim().is_empty() {
            return;
        }
        self.composer_textarea.update(cx, |ta, cx| {
            ta.set_value(prompt.clone(), window, cx);
            ta.focus(window, cx);
        });
        self.on_composer_draft_changed(prompt, cx);
        cx.notify();
    }

    /// Removes all draft images in the active composer (e.g. quick recovery when switching to remote, `005` / D5).
    pub fn clear_active_draft_images(&mut self, cx: &mut Context<Self>) {
        let active_key = self.store.active_composer_draft_key();
        let ids: Vec<String> = self
            .store
            .draft_images_for(active_key.as_deref())
            .iter()
            .map(|img| img.id.clone())
            .collect();
        for id in ids {
            self.remove_draft_image(id, cx);
        }
        cx.notify();
    }

    pub fn select_slash_menu_index(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Strict IME guard: never mutate textarea value while an IME marked range is active.
        if self.composer_textarea.read(cx).is_composing() {
            return;
        }
        let overlay = self.compute_slash_overlay_state(cx);
        let items = overlay.projection.selectable_items();
        let Some(item) = items.get(idx).cloned() else {
            return;
        };

        let snapshot = self.composer_textarea.read(cx);
        let current_text = snapshot.value().to_string();
        let cursor = snapshot.cursor();
        let trigger = detect_slash_trigger(&current_text, cursor);

        let new_text = strip_slash_trigger_for_chip(&current_text, trigger.as_ref());
        let confirmed_chip = match item {
            SlashMenuItem::Skill(skill) => ConfirmedSlashCommand {
                name: skill.name,
                kind: ConfirmedSlashKind::Skill {
                    source: skill.source,
                },
            },
            SlashMenuItem::HarnessCommand(cmd) => {
                if self.store.active_thread_id.is_none()
                    && self.store.active_remote_thread.is_none()
                    && self.store.selected_new_thread_harness != cmd.harness
                {
                    self.store.set_new_thread_harness(cmd.harness);
                    self.apply_new_session_defaults(cmd.harness, cx);
                }
                ConfirmedSlashCommand {
                    name: cmd.name,
                    kind: ConfirmedSlashKind::HarnessCommand {
                        harness: cmd.harness,
                    },
                }
            }
            SlashMenuItem::AgyCommand { command, .. } => {
                // Blank session selecting an agy native command aligns target harness to Agy
                // without spawning `agy.EXE` until the user actually submits.
                if self.store.active_thread_id.is_none()
                    && self.store.active_remote_thread.is_none()
                    && self.store.selected_new_thread_harness != HarnessKind::Agy
                {
                    self.store.set_new_thread_harness(HarnessKind::Agy);
                    self.apply_new_session_defaults(HarnessKind::Agy, cx);
                }
                ConfirmedSlashCommand {
                    name: command.name,
                    kind: ConfirmedSlashKind::AgyCommand,
                }
            }
            SlashMenuItem::LocalTemplate(template) => {
                let summary = template.config_summary();
                let outcome = self.store.apply_slash_template(&template);
                if self.is_new_session_draft() {
                    let target_harness = self.store.selected_new_thread_harness;
                    if outcome.applied_harness.is_some() {
                        if outcome.applied_model.is_none() {
                            self.apply_new_session_default_model_policy(target_harness, cx);
                        }
                        if outcome.applied_thinking.is_none() {
                            self.apply_new_session_default_thinking_policy(target_harness, cx);
                        }
                        self.apply_new_session_default_mode_policy(target_harness, cx);
                    }
                    if let Some(ref applied_model) = outcome.applied_model {
                        self.model_sync
                            .mark_user_picked_in_draft(target_harness, applied_model.clone());
                    }
                    if let Some(applied_thinking) = outcome.applied_thinking {
                        self.model_sync
                            .mark_user_picked_thinking_in_draft(target_harness, applied_thinking);
                    }
                }
                if let Some(tid) = self.store.active_thread_id.clone()
                    && (outcome.applied_model.is_some() || outcome.applied_thinking.is_some())
                {
                    self.dispatch_core_command(UiCommand::UpdateThreadConfig {
                        thread_id: tid,
                        model_id: Some(self.store.selected_model_id.clone()),
                        thinking_level: Some(self.store.thinking_level),
                    });
                }
                if let Some(notice) = outcome.notice {
                    self.last_core_error = Some(notice);
                }
                ConfirmedSlashCommand {
                    name: template.name,
                    kind: ConfirmedSlashKind::LocalTemplate {
                        body: outcome.body,
                        config_summary: summary,
                    },
                }
            }
        };

        self.slash_menu_manual_open = false;
        self.slash_menu_dismissed_text = Some(new_text.clone());
        self.slash_menu_selected_index = 0;

        let active_key = self.store.active_composer_draft_key();
        self.confirmed_slash_commands
            .insert(active_key.clone(), confirmed_chip);
        let payload = self
            .store
            .set_draft_text(active_key.as_deref(), new_text.clone());
        if self.core_handle.is_some() {
            self.schedule_draft_save(payload, cx);
        }
        if new_text != current_text {
            self.composer_textarea.update(cx, |textarea, cx| {
                textarea.set_value(new_text, window, cx);
                textarea.focus(window, cx);
            });
        } else {
            self.composer_textarea
                .update(cx, |textarea, cx| textarea.focus(window, cx));
        }
        cx.notify();
    }

    pub fn open_slash_template_manager(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.composer_menu = None;
        self.slash_menu_manual_open = false;
        self.slash_template_modal_open = true;
        self.slash_template_feedback = None;
        if let Some(first) = self.store.slash_templates.first().cloned() {
            self.edit_slash_template(first, window, cx);
        } else {
            self.begin_new_slash_template(window, cx);
        }
    }

    pub fn close_slash_template_manager(&mut self, cx: &mut Context<Self>) {
        self.slash_template_modal_open = false;
        self.slash_template_feedback = None;
        cx.notify();
    }

    pub fn begin_new_slash_template(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.slash_template_editing_original_name = None;
        self.slash_template_harness = None;
        self.slash_template_thinking = None;
        self.slash_template_feedback = None;
        self.slash_template_name_input
            .update(cx, |inp, cx| inp.set_value("", window, cx));
        self.slash_template_desc_input
            .update(cx, |inp, cx| inp.set_value("", window, cx));
        self.slash_template_model_input
            .update(cx, |inp, cx| inp.set_value("", window, cx));
        self.slash_template_body_textarea
            .update(cx, |ta, cx| ta.set_value("", window, cx));
        cx.notify();
    }

    pub fn edit_slash_template(
        &mut self,
        tpl: SlashPromptTemplate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.slash_template_editing_original_name = Some(tpl.name.clone());
        self.slash_template_harness = tpl.harness;
        self.slash_template_thinking = tpl.thinking;
        self.slash_template_feedback = None;
        self.slash_template_name_input
            .update(cx, |inp, cx| inp.set_value(tpl.name, window, cx));
        self.slash_template_desc_input
            .update(cx, |inp, cx| inp.set_value(tpl.description, window, cx));
        self.slash_template_model_input.update(cx, |inp, cx| {
            inp.set_value(tpl.model.unwrap_or_default(), window, cx)
        });
        self.slash_template_body_textarea
            .update(cx, |ta, cx| ta.set_value(tpl.body, window, cx));
        cx.notify();
    }

    pub fn set_slash_template_harness(
        &mut self,
        harness: Option<HarnessKind>,
        cx: &mut Context<Self>,
    ) {
        self.slash_template_harness = harness;
        cx.notify();
    }

    pub fn set_slash_template_thinking(
        &mut self,
        thinking: Option<ThinkingLevel>,
        cx: &mut Context<Self>,
    ) {
        self.slash_template_thinking = thinking;
        cx.notify();
    }

    pub fn save_slash_template_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw_name = self.slash_template_name_input.read(cx).value().to_string();
        let raw_desc = self.slash_template_desc_input.read(cx).value().to_string();
        let raw_model = self.slash_template_model_input.read(cx).value().to_string();
        let raw_body = self
            .slash_template_body_textarea
            .read(cx)
            .value()
            .to_string();

        let form_model = (!raw_model.trim().is_empty()).then(|| raw_model.trim().to_string());
        let parsed_res = if raw_body.trim_start().starts_with("---\n")
            || raw_body.trim_start().starts_with("---\r\n")
        {
            parse_slash_template_markdown(&raw_name, &raw_desc, &raw_body).map(|mut tpl| {
                if tpl.harness.is_none() {
                    tpl.harness = self.slash_template_harness;
                }
                if tpl.model.is_none() {
                    tpl.model = form_model;
                }
                if tpl.thinking.is_none() {
                    tpl.thinking = self.slash_template_thinking;
                }
                tpl
            })
        } else {
            SlashPromptTemplate {
                name: raw_name,
                description: raw_desc,
                body: raw_body,
                harness: self.slash_template_harness,
                model: form_model,
                thinking: self.slash_template_thinking,
            }
            .validated()
        };

        let template = match parsed_res {
            Ok(tpl) => tpl,
            Err(err) => {
                self.slash_template_feedback = Some((true, err));
                cx.notify();
                return;
            }
        };

        let renamed_from = self
            .slash_template_editing_original_name
            .as_deref()
            .filter(|orig| !orig.eq_ignore_ascii_case(&template.name))
            .map(str::to_string);

        if let Some(old_name) = renamed_from {
            self.store.delete_slash_template_local(&old_name);
            if self.core_handle.is_some() {
                self.dispatch_core_command(UiCommand::DeleteSlashTemplate { name: old_name });
            }
        }
        let saved_name = template.name.clone();
        let _ = self.store.upsert_slash_template_local(template.clone());
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::UpsertSlashTemplate {
                template: template.clone(),
            });
        }
        self.edit_slash_template(template, window, cx);
        self.slash_template_feedback = Some((false, format!("已保存模板 /{saved_name}")));
        self.mark_inline_check("slash-template-save", cx);
        self.show_toast(
            crate::theme::ToastTone::Success,
            format!("已保存模板 /{saved_name}"),
            cx,
        );
        cx.notify();
    }

    pub fn request_delete_slash_template(&mut self, name: String, cx: &mut Context<Self>) {
        self.pending_slash_template_delete_confirm = Some(name);
        cx.notify();
    }

    pub fn cancel_delete_slash_template_confirm(&mut self, cx: &mut Context<Self>) {
        if self.pending_slash_template_delete_confirm.take().is_some() {
            cx.notify();
        }
    }

    pub fn delete_slash_template(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_slash_template_delete_confirm = None;
        self.store.delete_slash_template_local(&name);
        if self.core_handle.is_some() {
            self.dispatch_core_command(UiCommand::DeleteSlashTemplate { name: name.clone() });
        }
        self.begin_new_slash_template(window, cx);
        self.slash_template_feedback = Some((false, format!("已删除模板 /{name}")));
        self.show_toast(
            crate::theme::ToastTone::Success,
            format!("已删除模板 /{name}"),
            cx,
        );
        cx.notify();
    }
}

pub(super) fn step_wrapped_index(current: usize, len: usize, delta: isize) -> usize {
    if len == 0 {
        return 0;
    }
    if delta < 0 {
        if current == 0 || current >= len {
            len - 1
        } else {
            current - 1
        }
    } else if delta > 0 {
        (current + 1) % len
    } else {
        current.min(len - 1)
    }
}

pub(super) fn should_clear_confirmed_slash_on_backspace(
    cursor: usize,
    selection_empty: bool,
    has_confirmed_slash: bool,
) -> bool {
    has_confirmed_slash && cursor == 0 && selection_empty
}

pub(super) struct ExternalPathsDropOutcome {
    pub attached_images: usize,
    pub attached_files: usize,
    pub draft_payload: Option<DraftPayload>,
}

/// Pure external file/directory drop ingestion pipeline (`WO-012`).
///
/// - Supported local image files keep existing `ImageAttachment` visual ingestion behavior
///   (thumbnails + multimodal image attachment, rejecting remote image drops cleanly).
/// - Any non-image file or directory is attached as a lightweight [`FilePathAttachment`] carrying
///   its verbatim full path (never reading file contents into memory, automatically deduplicated).
pub(super) fn ingest_external_paths_into_store(
    paths: &[PathBuf],
    store: &mut WorkbenchStore,
    attachments_dir: &Path,
    last_error: &mut Option<String>,
) -> ExternalPathsDropOutcome {
    let active_key = store.active_composer_draft_key();
    let is_remote = store.is_remote_composer_target();
    let now_ms = unix_epoch_ms();

    let mut attached_images = 0usize;
    let mut attached_files = 0usize;
    let mut last_payload: Option<DraftPayload> = None;
    let mut first_error: Option<String> = None;

    for path in paths {
        if path.is_file() && is_supported_image_file_extension(path) {
            if is_remote {
                if first_error.is_none() {
                    first_error = Some(
                        "跨电脑远端会话不支持拖入或发送图片附件，请切换至本机会话".to_string(),
                    );
                }
                continue;
            }
            let file_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string);
            match std::fs::read(path) {
                Ok(bytes) => {
                    match ingest_image_bytes(
                        attachments_dir,
                        &bytes,
                        None,
                        file_name.as_deref(),
                        now_ms,
                    ) {
                        Ok(att) => match store.attach_draft_image(active_key.as_deref(), att) {
                            Ok(payload) => {
                                attached_images += 1;
                                last_payload = Some(payload);
                            }
                            Err(err) => {
                                if first_error.is_none() {
                                    first_error = Some(err);
                                }
                            }
                        },
                        Err(err) => {
                            if first_error.is_none() {
                                first_error = Some(err);
                            }
                        }
                    }
                }
                Err(err) => {
                    if first_error.is_none() {
                        first_error =
                            Some(format!("读取拖入图片文件失败（{}）：{err}", path.display()));
                    }
                }
            }
            continue;
        }

        if is_remote {
            if first_error.is_none() {
                first_error = Some(REMOTE_LOCAL_PATH_BLOCKED_MSG.to_string());
            }
            continue;
        }

        if let Some(file_att) = FilePathAttachment::from_path(path)
            && let Some(payload) = store.attach_draft_file(active_key.as_deref(), file_att)
        {
            attached_files += 1;
            last_payload = Some(payload);
        }
    }

    if (attached_images > 0 || attached_files > 0) && first_error.is_none() {
        *last_error = None;
    }
    if let Some(err) = first_error {
        *last_error = Some(err);
    }

    ExternalPathsDropOutcome {
        attached_images,
        attached_files,
        draft_payload: last_payload,
    }
}

pub(super) struct ClipboardPasteOutcome {
    pub handled: bool,
    pub draft_payload: Option<DraftPayload>,
}

/// Pure clipboard-item ingestion pipeline shared by `Textarea::on_paste` and `capture_key_down`
/// (`V3-14`).
pub(super) fn ingest_clipboard_item_into_store(
    clip: &ClipboardItem,
    is_composing: bool,
    store: &mut WorkbenchStore,
    attachments_dir: &Path,
    last_error: &mut Option<String>,
) -> ClipboardPasteOutcome {
    if is_composing {
        return ClipboardPasteOutcome {
            handled: false,
            draft_payload: None,
        };
    }

    let mut clipboard_images: Vec<(Vec<u8>, Option<&'static str>, Option<String>)> = Vec::new();
    let mut file_image_paths = Vec::new();
    let mut has_non_image_external_paths = false;

    for entry in clip.entries() {
        match entry {
            ClipboardEntry::Image(img) => {
                let mime = match img.format {
                    ImageFormat::Png => Some("image/png"),
                    ImageFormat::Jpeg => Some("image/jpeg"),
                    ImageFormat::Webp => Some("image/webp"),
                    ImageFormat::Gif => Some("image/gif"),
                    ImageFormat::Bmp => Some("image/bmp"),
                    _ => None,
                };
                clipboard_images.push((img.bytes.clone(), mime, None));
            }
            ClipboardEntry::ExternalPaths(ext_paths) => {
                for p in ext_paths.paths() {
                    if p.is_file() && is_supported_image_file_extension(p) {
                        file_image_paths.push(p.clone());
                    } else {
                        has_non_image_external_paths = true;
                    }
                }
            }
            _ => {}
        }
    }

    // P0 security ban: pasting local file paths into a remote session is blocked cleanly.
    if store.is_remote_composer_target()
        && has_non_image_external_paths
        && clipboard_images.is_empty()
        && file_image_paths.is_empty()
    {
        *last_error = Some(REMOTE_LOCAL_PATH_BLOCKED_MSG.to_string());
        return ClipboardPasteOutcome {
            handled: true,
            draft_payload: None,
        };
    }

    // Ordinary text or non-image paths fall through untouched to `Textarea`.
    if clipboard_images.is_empty() && file_image_paths.is_empty() {
        return ClipboardPasteOutcome {
            handled: false,
            draft_payload: None,
        };
    }

    // Cross-host remote threads strictly forbid image attachments (v3 hard redline).
    if store.is_remote_composer_target() {
        *last_error = Some("跨电脑远端会话不支持粘贴或发送图片附件，请切换至本机会话".to_string());
        return ClipboardPasteOutcome {
            handled: true,
            draft_payload: None,
        };
    }

    if clipboard_images.is_empty() {
        for path in file_image_paths {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string);
            match std::fs::read(&path) {
                Ok(bytes) => clipboard_images.push((bytes, None, name)),
                Err(err) => {
                    *last_error = Some(format!(
                        "读取剪贴板图片文件失败（{}）：{err}",
                        path.display()
                    ));
                    return ClipboardPasteOutcome {
                        handled: true,
                        draft_payload: None,
                    };
                }
            }
        }
    }

    let active_key = store.active_composer_draft_key();
    let now_ms = unix_epoch_ms();
    let mut last_payload: Option<DraftPayload> = None;
    let mut first_error: Option<String> = None;

    for (raw_bytes, mime_hint, file_name) in clipboard_images {
        match ingest_image_bytes(
            attachments_dir,
            &raw_bytes,
            mime_hint,
            file_name.as_deref(),
            now_ms,
        ) {
            Ok(att) => match store.attach_draft_image(active_key.as_deref(), att) {
                Ok(payload) => {
                    last_payload = Some(payload);
                }
                Err(err) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                    break;
                }
            },
            Err(err) => {
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
        }
    }

    if last_payload.is_some() && first_error.is_none() {
        *last_error = None;
    }
    if let Some(err) = first_error {
        *last_error = Some(err);
    }

    ClipboardPasteOutcome {
        handled: true,
        draft_payload: last_payload,
    }
}

#[cfg(test)]
mod dock_tests {
    use super::*;

    #[test]
    fn wo040_real_diff_can_queue_until_the_file_changes() {
        use crate::right_panel::files::{GitGroup, git_base};
        use crate::thread::annotations::DiffAnchor;
        use std::{fs, process::Command};

        let mut store = WorkbenchStore::with_demo_data();
        let key = store.active_composer_draft_key().unwrap();
        let dir = std::env::temp_dir().join(format!("wo040-diff-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&dir)
                .status()
                .unwrap()
                .success()
        );
        let root = dir.to_str().unwrap();
        let file = dir.join("文件%7C.txt");
        fs::write(&file, "one\ntwo\n").unwrap();
        let anchor = DiffAnchor {
            thread: key.clone(),
            root: root.into(),
            path: "文件%7C.txt".into(),
            base: git_base(root).unwrap(),
            group: GitGroup::Untracked,
            old: false,
            number: 2,
            original: "two".into(),
            stale: false,
        };
        let ann = anchor.annotation("diff-1".into(), "note".into());
        store.upsert_draft_annotation(Some(&key), ann.clone());
        let mut queue = ThreadMessageQueueState::default();
        let mut chips = BTreeMap::new();
        let (queued, _) =
            enqueue_draft_into_queue(&mut store, &mut chips, &mut queue, &key, String::new())
                .expect("fresh WO-039 annotation");
        assert!(!queue.previews_for(&key)[0].summary.contains("已过期"));
        let merged = merge_queued_messages_for_steer(&[queued], store.active_harness()).unwrap();
        assert_eq!(merged.annotations, [ann.clone()]);
        assert!(!has_stale_annotations(&merged.annotations));
        fs::write(&file, "one\nchanged\n").unwrap();
        assert!(has_stale_annotations(&merged.annotations));
        let before = store.upsert_draft_annotation(Some(&key), ann);
        let rejected =
            enqueue_draft_into_queue(&mut store, &mut chips, &mut queue, &key, String::new());
        fs::remove_dir_all(dir).unwrap();
        assert!(rejected.is_none());
        assert_eq!(store.draft_payload_for(Some(&key)), before);
        assert_eq!(queue.len_for(&key), 1);
    }

    #[test]
    fn wo040_fenced_preview_select_all_compares_only_rendered_code() {
        use workbench_core::model::wrap_code_as_markdown_fence;
        for language in ["rust", "text"] {
            let quote = "第一行\n```\nlast";
            let source = wrap_code_as_markdown_fence(language, "第一行\r\n```\r\nlast");
            let ann = DraftAnnotation::new("a", "file-preview:x", 0..source.len(), quote, "note");
            assert!(!stale_excerpt(&ann, &source, true));
            assert!(stale_excerpt(&ann, &source.replace("last", "edit"), true));
            let start = source.find("last").unwrap();
            let part =
                DraftAnnotation::new("b", "file-preview:x", start..start + 4, "last", "note");
            assert!(!stale_excerpt(&part, &source, true));
            assert!(stale_excerpt(&part, &source.replace("last", "edit"), true));
        }
    }

    #[test]
    fn queue_rejects_text_from_a_different_thread_without_consuming_the_draft() {
        let mut store = WorkbenchStore::with_demo_data();
        let child = "other-thread";
        store.set_draft_text(Some(child), "child".into());
        store.upsert_draft_annotation(
            Some(child),
            DraftAnnotation::new("a", "m", 0..1, "x", "note"),
        );
        let mut queue = ThreadMessageQueueState::default();
        assert!(
            enqueue_draft_into_queue(
                &mut store,
                &mut BTreeMap::new(),
                &mut queue,
                child,
                "parent".into()
            )
            .is_none()
        );
        assert_eq!(store.draft_for(Some(child)), "child");
        assert_eq!(store.draft_annotations_for(Some(child)).len(), 1);
        assert!(queue.is_empty_for(child));
    }

    #[test]
    fn stale_queue_attempt_keeps_the_complete_payload() {
        let mut store = WorkbenchStore::with_demo_data();
        let key = store.active_composer_draft_key().unwrap();
        store.set_draft_text(Some(&key), "follow up".into());
        store.upsert_draft_annotation(
            Some(&key),
            DraftAnnotation::new(
                "a",
                format!("workbench-diff-v1|{key}|root|file|base|未暂存|false|409|true"),
                0..1,
                "x",
                "note",
            ),
        );
        let before = store.draft_payload_for(Some(&key));
        let mut queue = ThreadMessageQueueState::default();
        assert!(
            enqueue_draft_into_queue(
                &mut store,
                &mut BTreeMap::new(),
                &mut queue,
                &key,
                before.text.clone()
            )
            .is_none()
        );
        assert_eq!(store.draft_payload_for(Some(&key)), before);
        assert!(queue.is_empty_for(&key));
    }

    #[test]
    fn switching_equal_drafts_preserves_zero_and_reversed_selection() {
        let mut state = ThreadMessageQueueState::default();
        assert_eq!(state.switch_editor("parent".into(), vec![]), Some(vec![]));
        assert_eq!(
            state.switch_editor("child".into(), vec![(0..0, false)]),
            Some(vec![])
        );
        assert_eq!(
            state.switch_editor("parent".into(), vec![(0..6, true)]),
            Some(vec![(0..0, false)])
        );
        assert_eq!(
            state.switch_editor("parent".into(), vec![(3..3, false)]),
            None
        );
        assert_eq!(
            state.switch_editor("child".into(), vec![(0..0, false)]),
            Some(vec![(0..6, true)])
        );
    }

    #[test]
    fn diff_owner_and_stale_flag_guard_both_draft_and_queue() {
        let mut ann = DraftAnnotation::new(
            "a",
            "workbench-diff-v1|p%7C1|root|file|base|未暂存|false|409|false",
            0..1,
            "x",
            "note",
        );
        assert!(!blocked_diff_target(&ann, Some("p|1")));
        assert!(blocked_diff_target(&ann, Some("child")));
        assert!(blocked_diff_target(&ann, None));
        ann.target_item_id = ann.target_item_id.replace("409|false", "409|true");
        assert!(blocked_diff_target(&ann, Some("p|1")));
        ann.target_item_id = "workbench-diff-v1|p%7C1|false".into();
        assert!(blocked_diff_target(&ann, Some("p|1")));
        ann.target_item_id = "message-id".into();
        assert!(!blocked_diff_target(&ann, Some("child")));
    }

    #[test]
    fn stale_source_does_not_become_valid_when_the_note_is_edited() {
        let mut ann = DraftAnnotation::new("a", "m", 0..6, "原文", "note");
        assert!(!stale_excerpt(&ann, "原文", true));
        ann.note = "new".into();
        assert!(stale_excerpt(&ann, "改动", true));
        assert!(stale_excerpt(&ann, "短", true));
        assert!(stale_excerpt(&ann, "**原文**", false)); // 6 is inside the second UTF-8 character.
        ann.source_end = "**原文**".len();
        assert!(!stale_excerpt(&ann, "**原文**", false));
    }
}
