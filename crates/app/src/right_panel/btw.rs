//! Two-stage isolated `/btw` sidebar explain panel (`WO-120B`):
//! - **Stage 1 (`BtwPanelMode::Queue`)**: Collect excerpts from the main transcript (zero network
//!   requests while collecting), attach optional per-item follow-up questions, pick target engine,
//!   optionally add a unified question, and explicitly trigger「发送并打开侧边解释」.
//! - **Stage 2 (`BtwPanelMode::Session`)**: Isolated read-only side conversation initialized from
//!   a frozen tail snapshot of the main thread (never writes SQLite `threads` / `transcript_items`,
//!   never mutates active turns), supports streaming deltas, stop/retry, multi-turn follow-ups,
//!   explicit one-click citation back into the main composer's quote slot, return to queue, and
//!   close/clear.

use gpui::{
    Context, Entity, Hsla, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Subscription, div, prelude::FluentBuilder as _, px, rgb,
    svg,
};
use gpui_component::input::{Input, InputState};
use gpui_kit_assets::IconName;
use workbench_core::command::{BtwPromptExcerpt, BtwPromptHistoryTurn, build_btw_explain_prompt};
use workbench_core::model::{
    DraftAnnotation, HarnessKind, ThreadSummary, TranscriptItem, WorkbenchStore,
};
use workbench_core::theme::SignalPriority;

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;
use crate::thread::annotations::BtwQueueItem;

/// Synthetic `DraftAnnotation::target_item_id` marking a pure quote reference cited from a `/btw`
/// side-explain conclusion back into the main composer quote slot (`WO-120B`).
pub const BTW_CONCLUSION_TARGET_ID: &str = "btw-conclusion";

/// Maximum bytes kept for one transcript message inside the frozen `/btw` context snapshot.
const MAX_SNAPSHOT_ITEM_BYTES: usize = 560;
/// Maximum total UTF-8 bytes kept for the frozen `/btw` main-thread tail snapshot.
const MAX_SNAPSHOT_TOTAL_BYTES: usize = 4096;
/// Maximum recent transcript entries scanned when freezing the main-thread tail snapshot.
const MAX_SNAPSHOT_TAIL_ITEMS: usize = 8;

/// Active view stage of the right-panel `/btw` inspector (`WO-120B`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BtwPanelMode {
    #[default]
    Queue,
    Session,
}

/// Speaker role inside an isolated `/btw` side-explain conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BtwMessageRole {
    User,
    Assistant,
}

/// Single message turn rendered inside the isolated `/btw` side-explain conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BtwChatMessage {
    pub id: String,
    pub role: BtwMessageRole,
    pub content: String,
    pub streaming: bool,
    pub error: Option<String>,
}

/// Per-thread in-memory `/btw` side-explain session state (`WO-120B`).
///
/// Generic over input handle `I` (`Entity<InputState>` in production GPUI, `()` in pure unit tests)
/// so production state transitions and unit tests execute the exact same implementation.
pub struct BtwSessionState<I = Entity<InputState>> {
    pub mode: BtwPanelMode,
    pub messages: Vec<BtwChatMessage>,
    pub snapshot_item_count: usize,
    pub context_snapshot: String,
    pub in_flight_request_id: Option<String>,
    pub collected_snapshot: Vec<BtwQueueItem>,
    pub follow_up_input: I,
    pub queue_question_input: I,
    pub item_question_input: I,
    pub selected_harness: Option<HarnessKind>,
    pub excerpts_collapsed: bool,
    pub editing_item_id: Option<String>,
    pub last_prompt: Option<String>,
    pub last_error: Option<String>,
    pub next_message_seq: u64,
    pub _subscriptions: Vec<Subscription>,
}

impl<I> BtwSessionState<I> {
    pub fn with_inputs(
        follow_up_input: I,
        queue_question_input: I,
        item_question_input: I,
        subscriptions: Vec<Subscription>,
    ) -> Self {
        Self {
            mode: BtwPanelMode::Queue,
            messages: Vec::new(),
            snapshot_item_count: 0,
            context_snapshot: String::new(),
            in_flight_request_id: None,
            collected_snapshot: Vec::new(),
            follow_up_input,
            queue_question_input,
            item_question_input,
            selected_harness: None,
            excerpts_collapsed: true,
            editing_item_id: None,
            last_prompt: None,
            last_error: None,
            next_message_seq: 1,
            _subscriptions: subscriptions,
        }
    }

    /// Returns `true` if a side-explain session has been opened (either streaming or with history).
    pub fn has_active_session(&self) -> bool {
        !self.messages.is_empty() || self.in_flight_request_id.is_some()
    }

    pub fn is_streaming(&self) -> bool {
        self.in_flight_request_id.is_some()
    }

    pub fn effective_harness(&self, fallback: HarnessKind) -> HarnessKind {
        self.selected_harness.unwrap_or(fallback)
    }

    fn alloc_message_id(&mut self, prefix: &str) -> String {
        let seq = self.next_message_seq;
        self.next_message_seq = self.next_message_seq.saturating_add(1);
        format!("btw-{prefix}-{seq}")
    }

    fn prompt_excerpts_from(items: &[BtwQueueItem]) -> Vec<BtwPromptExcerpt> {
        items
            .iter()
            .map(|item| BtwPromptExcerpt {
                source_label: item.source_label.clone(),
                quote: item.quote.clone(),
                question: (!item.question.trim().is_empty()).then(|| item.question.trim().to_string()),
            })
            .collect()
    }

    fn prior_history_turns(&self) -> Vec<BtwPromptHistoryTurn> {
        self.messages
            .iter()
            .filter(|m| !m.content.trim().is_empty())
            .map(|m| BtwPromptHistoryTurn {
                is_assistant: m.role == BtwMessageRole::Assistant,
                content: m.content.clone(),
            })
            .collect()
    }

    /// Transitions from Stage 1 (`Queue`) into Stage 2 (`Session`), freezing the main-thread tail
    /// snapshot & collected excerpts, appending the user turn + streaming assistant placeholder,
    /// and returning the complete read-only prompt to dispatch via `UiCommand::AskBtwSideExplain`.
    pub fn start_explain_session(
        &mut self,
        request_id: String,
        collected: Vec<BtwQueueItem>,
        user_question: &str,
        snapshot_item_count: usize,
        context_snapshot: String,
        harness: HarnessKind,
    ) -> String {
        let excerpts = Self::prompt_excerpts_from(&collected);
        let prompt = build_btw_explain_prompt(&excerpts, user_question, &context_snapshot, &[]);

        let user_summary = format_initial_btw_user_message(&collected, user_question);
        let user_msg_id = self.alloc_message_id("u");
        let assistant_msg_id = self.alloc_message_id("a");

        self.mode = BtwPanelMode::Session;
        self.snapshot_item_count = snapshot_item_count;
        self.context_snapshot = context_snapshot;
        self.collected_snapshot = collected;
        self.selected_harness = Some(harness);
        self.excerpts_collapsed = true;
        self.editing_item_id = None;
        self.last_error = None;
        self.last_prompt = Some(prompt.clone());
        self.in_flight_request_id = Some(request_id);
        self.messages = vec![
            BtwChatMessage {
                id: user_msg_id,
                role: BtwMessageRole::User,
                content: user_summary,
                streaming: false,
                error: None,
            },
            BtwChatMessage {
                id: assistant_msg_id,
                role: BtwMessageRole::Assistant,
                content: String::new(),
                streaming: true,
                error: None,
            },
        ];
        prompt
    }

    /// Appends a multi-turn follow-up question inside Stage 2 (`Session`) using the frozen
    /// snapshot + collected excerpts + prior side-session history, returning the new prompt.
    pub fn append_follow_up(&mut self, request_id: String, question: &str) -> String {
        let trimmed = question.trim();
        let excerpts = Self::prompt_excerpts_from(&self.collected_snapshot);
        let history = self.prior_history_turns();
        let prompt =
            build_btw_explain_prompt(&excerpts, trimmed, &self.context_snapshot, &history);

        let user_msg_id = self.alloc_message_id("u");
        let assistant_msg_id = self.alloc_message_id("a");
        self.mode = BtwPanelMode::Session;
        self.last_error = None;
        self.last_prompt = Some(prompt.clone());
        self.in_flight_request_id = Some(request_id);
        self.messages.push(BtwChatMessage {
            id: user_msg_id,
            role: BtwMessageRole::User,
            content: trimmed.to_string(),
            streaming: false,
            error: None,
        });
        self.messages.push(BtwChatMessage {
            id: assistant_msg_id,
            role: BtwMessageRole::Assistant,
            content: String::new(),
            streaming: true,
            error: None,
        });
        prompt
    }

    /// Prepares a retry of the last failed side-explain turn without duplicating the user turn.
    pub fn prepare_retry(&mut self, request_id: String) -> Option<String> {
        let prompt = self.last_prompt.clone()?;
        self.last_error = None;
        self.in_flight_request_id = Some(request_id);
        if let Some(last) = self.messages.last_mut()
            && last.role == BtwMessageRole::Assistant
        {
            last.content.clear();
            last.streaming = true;
            last.error = None;
        } else {
            let assistant_msg_id = self.alloc_message_id("a");
            self.messages.push(BtwChatMessage {
                id: assistant_msg_id,
                role: BtwMessageRole::Assistant,
                content: String::new(),
                streaming: true,
                error: None,
            });
        }
        Some(prompt)
    }

    /// Appends a streaming text delta if `request_id` matches the currently active side request.
    pub fn apply_delta(&mut self, request_id: &str, delta: &str) -> bool {
        if self.in_flight_request_id.as_deref() != Some(request_id) || delta.is_empty() {
            return false;
        }
        if let Some(last) = self.messages.last_mut()
            && last.role == BtwMessageRole::Assistant
        {
            last.content.push_str(delta);
            last.streaming = true;
            return true;
        }
        let assistant_msg_id = self.alloc_message_id("a");
        self.messages.push(BtwChatMessage {
            id: assistant_msg_id,
            role: BtwMessageRole::Assistant,
            content: delta.to_string(),
            streaming: true,
            error: None,
        });
        true
    }

    /// Marks the active side request finished if `request_id` matches.
    pub fn apply_finished(
        &mut self,
        request_id: &str,
        ok: bool,
        error: Option<String>,
    ) -> bool {
        if self.in_flight_request_id.as_deref() != Some(request_id) {
            return false;
        }
        self.in_flight_request_id = None;
        let normalized_err = if ok {
            None
        } else {
            Some(error.unwrap_or_else(|| "旁白解释未能完成".to_string()))
        };
        self.last_error = normalized_err.clone();
        if let Some(last) = self.messages.last_mut()
            && last.role == BtwMessageRole::Assistant
        {
            last.streaming = false;
            last.error = normalized_err;
        }
        true
    }

    /// Extracts the latest non-empty assistant response (or concise summary) for citing back into
    /// the main composer quote slot.
    pub fn latest_assistant_conclusion(&self) -> Option<String> {
        let raw = self
            .messages
            .iter()
            .rev()
            .find(|m| m.role == BtwMessageRole::Assistant && !m.content.trim().is_empty())?
            .content
            .trim();
        Some(truncate_utf8_ellipsis(raw, 480))
    }

    /// Builds a pure quote-only `DraftAnnotation` carrying the latest side-explain conclusion so
    /// the user can opt into referencing it back in the main composer without polluting history.
    pub fn build_conclusion_quote_annotation(&self, annotation_id: String) -> Option<DraftAnnotation> {
        let conclusion = self.latest_assistant_conclusion()?;
        let len = conclusion.len();
        Some(DraftAnnotation::new(
            annotation_id,
            BTW_CONCLUSION_TARGET_ID.to_string(),
            0..len,
            conclusion,
            "",
        ))
    }

    /// Clears the side-explain session back to an empty Stage 1 (`Queue`) state and returns any
    /// in-flight `request_id` that must be cancelled via `UiCommand::CancelBtwSideExplain`.
    pub fn reset_and_clear(&mut self) -> Option<String> {
        let cancelled = self.in_flight_request_id.take();
        self.mode = BtwPanelMode::Queue;
        self.messages.clear();
        self.snapshot_item_count = 0;
        self.context_snapshot.clear();
        self.collected_snapshot.clear();
        self.excerpts_collapsed = true;
        self.editing_item_id = None;
        self.last_prompt = None;
        self.last_error = None;
        cancelled
    }
}

#[cfg(test)]
impl BtwSessionState<()> {
    pub fn new_for_test() -> Self {
        Self::with_inputs((), (), (), Vec::new())
    }
}

/// Captures a bounded, strictly read-only tail snapshot of the active main thread at the moment
/// the user explicitly clicks「发送并打开侧边解释」.
pub fn build_main_thread_context_snapshot(thread: Option<&ThreadSummary>) -> (usize, String) {
    let Some(thread) = thread else {
        return (0, String::new());
    };
    let count = thread.total_transcript_items.max(thread.transcript.len());
    let mut snippets: Vec<String> = Vec::new();
    let mut total_bytes = 0usize;

    for item in thread.transcript.iter().rev() {
        if snippets.len() >= MAX_SNAPSHOT_TAIL_ITEMS || total_bytes >= MAX_SNAPSHOT_TOTAL_BYTES {
            break;
        }
        let formatted = match item {
            TranscriptItem::UserMessage { content, .. } if !content.trim().is_empty() => {
                let body = truncate_utf8_ellipsis(content.trim(), MAX_SNAPSHOT_ITEM_BYTES);
                Some(format!("[用户] {body}"))
            }
            TranscriptItem::AssistantMessage { content, .. } if !content.trim().is_empty() => {
                let body = truncate_utf8_ellipsis(content.trim(), MAX_SNAPSHOT_ITEM_BYTES);
                Some(format!("[助手] {body}"))
            }
            TranscriptItem::ToolCall(rec) => {
                let summary = truncate_utf8_ellipsis(&rec.collapsed_summary(), 200);
                if summary.is_empty() {
                    None
                } else {
                    Some(format!("[工具 {}] {summary}", rec.tool_name))
                }
            }
            _ => None,
        };
        if let Some(line) = formatted {
            let add_len = line.len().saturating_add(1);
            if total_bytes.saturating_add(add_len) > MAX_SNAPSHOT_TOTAL_BYTES && !snippets.is_empty()
            {
                break;
            }
            total_bytes = total_bytes.saturating_add(add_len);
            snippets.push(line);
        }
    }

    snippets.reverse();
    (count, snippets.join("\n"))
}

fn format_initial_btw_user_message(collected: &[BtwQueueItem], user_question: &str) -> String {
    let q = user_question.trim();
    let mut out = String::new();
    if !collected.is_empty() {
        out.push_str(&format!("请解释以下 {} 个片段", collected.len()));
        if !q.is_empty() {
            out.push_str("：");
            out.push_str(q);
        }
        for (idx, item) in collected.iter().enumerate() {
            let preview = truncate_utf8_ellipsis(item.quote.trim(), 72);
            out.push_str(&format!("\n[{}] {}", idx + 1, preview));
            if !item.question.trim().is_empty() {
                out.push_str(&format!(" — 追问：{}", item.question.trim()));
            }
        }
    } else if !q.is_empty() {
        out.push_str(q);
    } else {
        out.push_str("请基于主会话上下文给出简明解释");
    }
    out
}

fn truncate_utf8_ellipsis(input: &str, max_bytes: usize) -> String {
    let trimmed = input.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", trimmed[..end].trim_end())
}

fn btw_scroll(id: impl Into<SharedString>) -> gpui::Stateful<gpui::Div> {
    let id: SharedString = id.into();
    div()
        .id(id)
        .flex_1()
        .min_h(px(0.))
        .overflow_y_scroll()
        .px(px(14.))
        .py(px(12.))
        .flex()
        .flex_col()
        .gap(px(10.))
}

/// Renders the two-stage `/btw` sidebar explain page (`Queue` or `Session`).
pub fn render_btw_explain_page(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    items: &[BtwQueueItem],
    session: Option<&BtwSessionState>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let mode = session.map(|s| s.mode).unwrap_or(BtwPanelMode::Queue);
    match mode {
        BtwPanelMode::Queue => {
            render_btw_queue_stage(theme, store, items, session, cx).into_any_element()
        }
        BtwPanelMode::Session => {
            render_btw_session_stage(theme, store, session, cx).into_any_element()
        }
    }
}

/// Stage 1 (`BtwPanelMode::Queue`): collection list + per-item question inline editor + bottom
/// unified question input, engine quick-picker, clear & primary send action.
fn render_btw_queue_stage(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    items: &[BtwQueueItem],
    session: Option<&BtwSessionState>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let aside = theme.aside_accent();
    let aside_soft = theme.aside_soft();
    let aside_border = theme.aside_border();
    let dark_ink = Hsla::from(rgb(0x18181B));

    let active_harness = session
        .map(|s| s.effective_harness(store.active_harness()))
        .unwrap_or_else(|| store.active_harness());
    let has_active_session = session.is_some_and(BtwSessionState::has_active_session);
    let session_streaming = session.is_some_and(BtwSessionState::is_streaming);
    let editing_item_id = session.and_then(|s| s.editing_item_id.as_deref());
    let queue_question_non_empty = session
        .map(|s| !s.queue_question_input.read(cx).value().trim().is_empty())
        .unwrap_or(false);
    let can_send = !items.is_empty() || queue_question_non_empty;
    let main_msg_count = store
        .active_display_thread()
        .map(|t| t.total_transcript_items.max(t.transcript.len()))
        .unwrap_or(0);

    div()
        .id("right-panel-btw-queue-page")
        .flex_1()
        .min_h(px(0.))
        .flex()
        .flex_col()
        // Header strip
        .child(
            div()
                .px(px(14.))
                .py(px(10.))
                .border_b_1()
                .border_color(theme.line)
                .flex()
                .flex_col()
                .gap(px(5.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .px(px(6.))
                                        .py(px(1.))
                                        .rounded(px(5.))
                                        .bg(aside_soft)
                                        .border_1()
                                        .border_color(aside_border)
                                        .font(theme.fonts.mono_font.clone())
                                        .text_size(theme.fonts.meta())
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(aside)
                                        .child("/btw"),
                                )
                                .child(
                                    div()
                                        .text_size(theme.fonts.caption())
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .child(format!("待解释收集队列（{}）", items.len())),
                                ),
                        )
                        .child(
                            div()
                                .px(px(6.))
                                .py(px(2.))
                                .rounded(px(5.))
                                .bg(theme.good.opacity(0.10))
                                .border_1()
                                .border_color(theme.good.opacity(0.28))
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .child(
                                    svg()
                                        .path(IconName::ShieldCheck.path())
                                        .size(px(11.))
                                        .text_color(theme.good),
                                )
                                .child(
                                    div()
                                        .text_size(theme.fonts.meta())
                                        .text_color(theme.good)
                                        .child("不污染主会话"),
                                ),
                        ),
                )
                .child(
                    div()
                        .text_size(theme.fonts.meta())
                        .text_color(theme.text_faint)
                        .child("先收集片段（零请求），点击下方按钮才开启独立只读旁白会话。"),
                ),
        )
        // Optional resume banner if a side-explain session is already open / running
        .when(has_active_session, |col| {
            col.child(
                div()
                    .id("btn-btw-resume-session")
                    .mx(px(12.))
                    .mt(px(10.))
                    .px(px(10.))
                    .py(px(8.))
                    .rounded(px(9.))
                    .bg(aside_soft)
                    .border_1()
                    .border_color(aside_border)
                    .cursor_pointer()
                    .hover(|s| s.bg(aside.opacity(0.20)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.set_btw_panel_mode(BtwPanelMode::Session, window, cx);
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .min_w(px(0.))
                            .child(
                                svg()
                                    .path(IconName::Sparkles.path())
                                    .size(px(13.))
                                    .flex_shrink_0()
                                    .text_color(aside),
                            )
                            .child(
                                div()
                                    .text_size(theme.fonts.caption())
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .truncate()
                                    .child(if session_streaming {
                                        "旁白会话生成中 · 返回查看"
                                    } else {
                                        "旁白会话进行中 · 返回查看"
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .text_size(theme.fonts.meta())
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(aside)
                            .flex_shrink_0()
                            .child("返回 →"),
                    ),
            )
        })
        // Scrollable queue list
        .child(
            btw_scroll("btw-queue-scroll-list")
                .when(items.is_empty(), |list| {
                    list.child(
                        div()
                            .mt(px(14.))
                            .px(px(16.))
                            .py(px(18.))
                            .rounded(px(10.))
                            .bg(theme.bg)
                            .border_1()
                            .border_color(aside_border)
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                svg()
                                    .path(IconName::Sparkles.path())
                                    .size(px(22.))
                                    .text_color(aside),
                            )
                            .child(
                                div()
                                    .text_size(theme.fonts.caption())
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child("解释队列为空"),
                            )
                            .child(
                                div()
                                    .text_size(theme.fonts.meta())
                                    .text_color(theme.text_faint)
                                    .child("在对话中划词点击「侧栏解释」(B) 收集片段，或直接在下方输入问题发起旁白解释。"),
                            ),
                    )
                })
                .children(items.iter().enumerate().map(|(idx, item)| {
                    let jump_id = item.id.clone();
                    let edit_id = item.id.clone();
                    let edit_inline_id = item.id.clone();
                    let remove_id = item.id.clone();
                    let quote_text = item.quote.clone();
                    let source_label = item.source_label.clone();
                    let item_question = item.question.clone();
                    let is_editing = editing_item_id == Some(item.id.as_str());
                    let item_input = session.map(|s| s.item_question_input.clone());

                    div()
                        .id(SharedString::from(format!("btw-queue-item-{idx}")))
                        .w_full()
                        .p(px(10.))
                        .rounded(px(10.))
                        .bg(theme.bg)
                        .border_1()
                        .border_color(if is_editing {
                            aside_border
                        } else {
                            theme.line_strong
                        })
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .id(SharedString::from(format!("btn-btw-jump-{idx}")))
                                        .flex_1()
                                        .min_w(px(0.))
                                        .cursor_pointer()
                                        .hover(|s| s.text_color(aside))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.jump_to_btw_queue_item(&jump_id, cx);
                                        }))
                                        .child(
                                            div()
                                                .h(px(17.))
                                                .min_w(px(18.))
                                                .px(px(4.))
                                                .rounded(px(4.))
                                                .bg(aside)
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .flex_shrink_0()
                                                .child(
                                                    div()
                                                        .font(theme.fonts.mono_font.clone())
                                                        .font_features(theme.tabular_nums())
                                                        .text_size(theme.fonts.meta())
                                                        .font_weight(gpui::FontWeight::BOLD)
                                                        .text_color(dark_ink)
                                                        .child(format!("{}", idx + 1)),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .text_size(theme.fonts.meta())
                                                .text_color(theme.text_muted)
                                                .truncate()
                                                .child(format!("{source_label} ↗")),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(2.))
                                        .flex_shrink_0()
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "btn-btw-ask-{idx}"
                                                )))
                                                .w(px(22.))
                                                .h(px(22.))
                                                .rounded(theme.r_chip)
                                                .bg(if is_editing || !item_question.trim().is_empty() {
                                                    aside_soft
                                                } else {
                                                    theme.bg.opacity(0.0)
                                                })
                                                .cursor_pointer()
                                                .hover(|s| s.bg(theme.hover))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    if is_editing {
                                                        this.commit_btw_item_question(window, cx);
                                                    } else {
                                                        this.begin_edit_btw_item_question(
                                                            edit_id.clone(),
                                                            window,
                                                            cx,
                                                        );
                                                    }
                                                }))
                                                .child(
                                                    svg()
                                                        .path(if is_editing {
                                                            IconName::Check.path()
                                                        } else {
                                                            IconName::MessageSquare.path()
                                                        })
                                                        .size(px(12.))
                                                        .text_color(if is_editing
                                                            || !item_question.trim().is_empty()
                                                        {
                                                            aside
                                                        } else {
                                                            theme.text_faint
                                                        }),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "btn-btw-remove-{idx}"
                                                )))
                                                .w(px(22.))
                                                .h(px(22.))
                                                .rounded(theme.r_chip)
                                                .cursor_pointer()
                                                .hover(|s| s.bg(theme.hover))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.remove_btw_queue_item(
                                                        remove_id.clone(),
                                                        cx,
                                                    );
                                                }))
                                                .child(
                                                    svg()
                                                        .path(IconName::X.path())
                                                        .size(px(12.))
                                                        .text_color(theme.text_faint),
                                                ),
                                        ),
                                ),
                        )
                        // Purple left-bar excerpt preview
                        .child(
                            div()
                                .pl(px(8.))
                                .border_l_2()
                                .border_color(aside_border)
                                .text_size(theme.fonts.caption())
                                .text_color(theme.text)
                                .line_clamp(3)
                                .child(quote_text),
                        )
                        // Inline per-item follow-up editor or displayed note
                        .when(is_editing, |card| {
                            if let Some(ref input_ent) = item_input {
                                card.child(
                                    div()
                                        .mt(px(2.))
                                        .px(px(8.))
                                        .py(px(4.))
                                        .rounded(px(7.))
                                        .bg(theme.panel)
                                        .border_1()
                                        .border_color(aside_border)
                                        .flex()
                                        .items_center()
                                        .gap(px(6.))
                                        .child(
                                            div().flex_1().min_w(px(0.)).child(
                                                Input::new(input_ent)
                                                    .appearance(false)
                                                    .bordered(false)
                                                    .text_size(theme.fonts.meta())
                                                    .text_color(theme.text),
                                            ),
                                        )
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "btn-btw-ask-save-{idx}"
                                                )))
                                                .px(px(6.))
                                                .py(px(2.))
                                                .rounded(px(5.))
                                                .bg(aside_soft)
                                                .cursor_pointer()
                                                .hover(|s| s.bg(aside.opacity(0.24)))
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.commit_btw_item_question(window, cx);
                                                }))
                                                .child(
                                                    div()
                                                        .text_size(theme.fonts.meta())
                                                        .text_color(aside)
                                                        .child("确定"),
                                                ),
                                        ),
                                )
                            } else {
                                card
                            }
                        })
                        .when(!is_editing && !item_question.trim().is_empty(), |card| {
                            card.child(
                                div()
                                    .id(SharedString::from(format!(
                                        "btn-btw-ask-edit-inline-{idx}"
                                    )))
                                    .px(px(7.))
                                    .py(px(3.))
                                    .rounded(px(6.))
                                    .bg(aside_soft)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(aside.opacity(0.20)))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.begin_edit_btw_item_question(
                                            edit_inline_id.clone(),
                                            window,
                                            cx,
                                        );
                                    }))
                                    .child(
                                        div()
                                            .text_size(theme.fonts.meta())
                                            .text_color(aside)
                                            .child(format!("↳ {}", item_question.trim())),
                                    ),
                            )
                        })
                })),
        )
        // Bottom fixed dock
        .child(
            div()
                .flex_shrink_0()
                .px(px(12.))
                .py(px(10.))
                .bg(theme.panel)
                .border_t_1()
                .border_color(theme.line)
                .flex()
                .flex_col()
                .gap(px(8.))
                // Unified question input
                .when_some(session, |dock, sess| {
                    dock.child(
                        div()
                            .w_full()
                            .px(px(9.))
                            .py(px(6.))
                            .rounded(px(9.))
                            .bg(theme.bg)
                            .border_1()
                            .border_color(theme.line_strong)
                            .child(
                                Input::new(&sess.queue_question_input)
                                    .appearance(false)
                                    .bordered(false)
                                    .text_size(theme.fonts.caption())
                                    .text_color(theme.text),
                            ),
                    )
                })
                // Engine quick-select capsules
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .child(
                            div()
                                .text_size(theme.fonts.meta())
                                .text_color(theme.text_faint)
                                .flex_shrink_0()
                                .child("引擎"),
                        )
                        .children(
                            [HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy]
                                .into_iter()
                                .map(|kind| {
                                    let selected = kind == active_harness;
                                    div()
                                        .id(SharedString::from(format!(
                                            "btn-btw-engine-{}",
                                            kind.code()
                                        )))
                                        .h(px(22.))
                                        .px(px(8.))
                                        .rounded(px(6.))
                                        .bg(if selected {
                                            aside_soft
                                        } else {
                                            theme.bg
                                        })
                                        .border_1()
                                        .border_color(if selected {
                                            aside_border
                                        } else {
                                            theme.line
                                        })
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .flex()
                                        .items_center()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.select_btw_harness(kind, window, cx);
                                        }))
                                        .child(
                                            div()
                                                .text_size(theme.fonts.meta())
                                                .font_weight(if selected {
                                                    gpui::FontWeight::SEMIBOLD
                                                } else {
                                                    gpui::FontWeight::NORMAL
                                                })
                                                .text_color(if selected {
                                                    aside
                                                } else {
                                                    theme.text_muted
                                                })
                                                .child(kind.label()),
                                        )
                                }),
                        ),
                )
                // Clear + Primary purple send button row
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .id("btn-btw-queue-clear")
                                .h(px(30.))
                                .px(px(10.))
                                .rounded(theme.r_control)
                                .border_1()
                                .border_color(theme.line)
                                .when(!items.is_empty(), |btn| {
                                    btn.cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.clear_btw_queue(cx);
                                        }))
                                })
                                .when(items.is_empty(), |btn| btn.opacity(0.45))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    div()
                                        .text_size(theme.fonts.caption())
                                        .text_color(theme.text_muted)
                                        .child("清空"),
                                ),
                        )
                        .child(
                            div()
                                .id("btn-btw-send-explain")
                                .flex_1()
                                .h(px(30.))
                                .px(px(10.))
                                .rounded(theme.r_control)
                                .bg(if can_send {
                                    aside
                                } else {
                                    aside.opacity(0.32)
                                })
                                .when(can_send, |btn| {
                                    btn.cursor_pointer()
                                        .hover(|s| s.bg(aside.opacity(0.88)))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.submit_btw_explain(window, cx);
                                        }))
                                })
                                .flex()
                                .items_center()
                                .justify_center()
                                .gap(px(6.))
                                .child(
                                    svg()
                                        .path(IconName::Sparkles.path())
                                        .size(px(13.))
                                        .text_color(dark_ink),
                                )
                                .child(
                                    div()
                                        .text_size(theme.fonts.caption())
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(dark_ink)
                                        .truncate()
                                        .child("发送并打开侧边解释"),
                                ),
                        ),
                )
                .child(
                    div()
                        .text_size(theme.fonts.meta())
                        .text_color(theme.text_faint)
                        .child(format!(
                            "发送时冻结主会话快照（{main_msg_count} 条消息）· 只读无工具"
                        )),
                ),
        )
}

/// Stage 2 (`BtwPanelMode::Session`): isolated read-only side conversation with semantic badges,
/// collapsible collected-excerpts drawer, streaming messages, stop/retry, multi-turn follow-up
/// input, cite-back-to-main action, return-to-queue, and close-and-clear.
fn render_btw_session_stage(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    session: Option<&BtwSessionState>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let aside = theme.aside_accent();
    let aside_soft = theme.aside_soft();
    let aside_border = theme.aside_border();
    let dark_ink = Hsla::from(rgb(0x18181B));
    let err_sig = theme.signal(SignalPriority::Error);

    let Some(sess) = session else {
        return div()
            .id("right-panel-btw-session-empty")
            .flex_1()
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .text_size(theme.fonts.caption())
                    .text_color(theme.text_muted)
                    .child("尚未开启侧边旁白会话"),
            );
    };

    let harness_label = sess.effective_harness(store.active_harness()).label();
    let is_streaming = sess.is_streaming();
    let has_conclusion = sess.latest_assistant_conclusion().is_some();
    let follow_up_non_empty = !sess.follow_up_input.read(cx).value().trim().is_empty();
    let can_send_follow_up = !is_streaming && follow_up_non_empty;

    div()
        .id("right-panel-btw-session-page")
        .flex_1()
        .min_h(px(0.))
        .flex()
        .flex_col()
        // Top header + purple semantic badges
        .child(
            div()
                .px(px(12.))
                .py(px(10.))
                .border_b_1()
                .border_color(theme.line)
                .flex()
                .flex_col()
                .gap(px(7.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .min_w(px(0.))
                                .child(
                                    div()
                                        .px(px(6.))
                                        .py(px(1.))
                                        .rounded(px(5.))
                                        .bg(aside_soft)
                                        .border_1()
                                        .border_color(aside_border)
                                        .font(theme.fonts.mono_font.clone())
                                        .text_size(theme.fonts.meta())
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(aside)
                                        .child("/btw"),
                                )
                                .child(
                                    div()
                                        .text_size(theme.fonts.caption())
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .truncate()
                                        .child(format!("旁白解释 · {harness_label}")),
                                ),
                        )
                        .when(is_streaming, |row| {
                            row.child(
                                div()
                                    .id("btn-btw-stop-stream")
                                    .h(px(24.))
                                    .px(px(8.))
                                    .rounded(theme.r_chip)
                                    .bg(err_sig.bg)
                                    .border_1()
                                    .border_color(err_sig.border)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover))
                                    .flex()
                                    .items_center()
                                    .gap(px(4.))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.stop_btw_explain(cx);
                                    }))
                                    .child(
                                        svg()
                                            .path(IconName::X.path())
                                            .size(px(11.))
                                            .text_color(err_sig.ink),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme.fonts.meta())
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(err_sig.ink)
                                            .child("停止"),
                                    ),
                            )
                        }),
                )
                // Semantic isolation badges
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(5.))
                        .child(render_btw_badge(theme, "独立会话", true))
                        .child(render_btw_badge(
                            theme,
                            &format!("快照 @ 第 {} 条", sess.snapshot_item_count),
                            false,
                        ))
                        .child(render_btw_badge(theme, "只读无工具", false))
                        .child(render_btw_badge(theme, "不写入主历史", false)),
                ),
        )
        // Collapsible collected excerpts review drawer
        .when(!sess.collected_snapshot.is_empty(), |col| {
            let count = sess.collected_snapshot.len();
            let collapsed = sess.excerpts_collapsed;
            col.child(
                div()
                    .mx(px(12.))
                    .mt(px(8.))
                    .rounded(px(9.))
                    .bg(theme.bg)
                    .border_1()
                    .border_color(theme.line_strong)
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .id("btn-btw-toggle-excerpts")
                            .px(px(10.))
                            .py(px(6.))
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(6.))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_btw_collected_excerpts(cx);
                            }))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        svg()
                                            .path(IconName::Layers.path())
                                            .size(px(12.))
                                            .text_color(aside),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme.fonts.meta())
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(theme.text_muted)
                                            .child(format!("已收集片段（{count} 条）")),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(theme.fonts.meta())
                                    .text_color(theme.text_faint)
                                    .child(if collapsed { "展开 ▾" } else { "收起 ▴" }),
                            ),
                    )
                    .when(!collapsed, |box_el| {
                        box_el.child(
                            div()
                                .px(px(10.))
                                .pb(px(8.))
                                .flex()
                                .flex_col()
                                .gap(px(5.))
                                .children(sess.collected_snapshot.iter().enumerate().map(
                                    |(idx, item)| {
                                        let preview =
                                            truncate_utf8_ellipsis(item.quote.trim(), 96);
                                        let q = item.question.trim().to_string();
                                        div()
                                            .pl(px(7.))
                                            .border_l_2()
                                            .border_color(aside_border)
                                            .flex()
                                            .flex_col()
                                            .gap(px(2.))
                                            .child(
                                                div()
                                                    .text_size(theme.fonts.meta())
                                                    .text_color(theme.text_muted)
                                                    .child(format!("{}. {preview}", idx + 1)),
                                            )
                                            .when(!q.is_empty(), |row| {
                                                row.child(
                                                    div()
                                                        .text_size(theme.fonts.meta())
                                                        .text_color(aside)
                                                        .child(format!("↳ {q}")),
                                                )
                                            })
                                    },
                                )),
                        )
                    }),
            )
        })
        // Streaming conversation messages
        .child(
            btw_scroll("btw-session-messages-scroll").children(
                sess.messages.iter().enumerate().map(|(idx, msg)| {
                    let is_user = msg.role == BtwMessageRole::User;
                    if is_user {
                        div()
                            .id(SharedString::from(format!("btw-msg-u-{idx}")))
                            .w_full()
                            .px(px(10.))
                            .py(px(8.))
                            .rounded(px(10.))
                            .bg(theme.raised)
                            .border_1()
                            .border_color(theme.line)
                            .text_size(theme.fonts.caption())
                            .text_color(theme.text)
                            .child(msg.content.clone())
                    } else {
                        let body_text = if msg.content.is_empty() && msg.streaming {
                            "正在基于冻结快照生成只读解释…".to_string()
                        } else if msg.streaming {
                            format!("{} ▍", msg.content)
                        } else {
                            msg.content.clone()
                        };
                        let err_opt = msg.error.clone();
                        div()
                            .id(SharedString::from(format!("btw-msg-a-{idx}")))
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(5.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        svg()
                                            .path(IconName::Sparkles.path())
                                            .size(px(12.))
                                            .text_color(aside),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme.fonts.meta())
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(aside)
                                            .child(format!("旁白 · {harness_label}")),
                                    )
                                    .when(msg.streaming, |hdr| {
                                        hdr.child(
                                            div()
                                                .text_size(theme.fonts.meta())
                                                .text_color(theme.text_faint)
                                                .child("生成中…"),
                                        )
                                    }),
                            )
                            .when(!body_text.is_empty(), |el| {
                                el.child(
                                    div()
                                        .w_full()
                                        .px(px(10.))
                                        .py(px(8.))
                                        .rounded(px(9.))
                                        .bg(theme.bg)
                                        .border_1()
                                        .border_color(theme.line)
                                        .text_size(theme.fonts.caption())
                                        .text_color(if msg.content.is_empty() && msg.streaming {
                                            theme.text_muted
                                        } else {
                                            theme.text
                                        })
                                        .child(body_text),
                                )
                            })
                            .when_some(err_opt, |el, err_msg| {
                                el.child(
                                    div()
                                        .w_full()
                                        .px(px(10.))
                                        .py(px(8.))
                                        .rounded(px(8.))
                                        .bg(err_sig.bg)
                                        .border_1()
                                        .border_color(err_sig.border)
                                        .flex()
                                        .flex_col()
                                        .items_start()
                                        .gap(px(6.))
                                        .child(
                                            div()
                                                .text_size(theme.fonts.meta())
                                                .text_color(err_sig.ink)
                                                .child(err_msg),
                                        )
                                        .when(!is_streaming, |card| {
                                            card.child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "btn-btw-retry-{idx}"
                                                    )))
                                                    .h(px(24.))
                                                    .px(px(8.))
                                                    .rounded(theme.r_chip)
                                                    .bg(theme.raised)
                                                    .border_1()
                                                    .border_color(theme.line_strong)
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(theme.hover))
                                                    .flex()
                                                    .items_center()
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.retry_btw_explain(window, cx);
                                                    }))
                                                    .child(
                                                        div()
                                                            .text_size(theme.fonts.meta())
                                                            .text_color(theme.text)
                                                            .child("重试解释"),
                                                    ),
                                            )
                                        }),
                                )
                            })
                    }
                }),
            ),
        )
        // Bottom follow-up dock + quick actions
        .child(
            div()
                .flex_shrink_0()
                .px(px(12.))
                .py(px(10.))
                .bg(theme.panel)
                .border_t_1()
                .border_color(theme.line)
                .flex()
                .flex_col()
                .gap(px(8.))
                // Multi-turn follow-up input + send button
                .child(
                    div()
                        .w_full()
                        .px(px(8.))
                        .py(px(5.))
                        .rounded(px(9.))
                        .bg(theme.bg)
                        .border_1()
                        .border_color(theme.line_strong)
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div().flex_1().min_w(px(0.)).child(
                                Input::new(&sess.follow_up_input)
                                    .appearance(false)
                                    .bordered(false)
                                    .text_size(theme.fonts.caption())
                                    .text_color(theme.text),
                            ),
                        )
                        .child(
                            div()
                                .id("btn-btw-follow-up-send")
                                .h(px(26.))
                                .px(px(9.))
                                .rounded(px(7.))
                                .bg(if can_send_follow_up {
                                    aside
                                } else {
                                    aside.opacity(0.32)
                                })
                                .when(can_send_follow_up, |btn| {
                                    btn.cursor_pointer()
                                        .hover(|s| s.bg(aside.opacity(0.88)))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.submit_btw_follow_up(window, cx);
                                        }))
                                })
                                .flex()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .text_size(theme.fonts.meta())
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(dark_ink)
                                        .child("发送"),
                                ),
                        ),
                )
                // Primary cite-back action
                .child(
                    div()
                        .id("btn-btw-cite-to-main")
                        .w_full()
                        .h(px(28.))
                        .px(px(10.))
                        .rounded(theme.r_control)
                        .bg(if has_conclusion {
                            aside_soft
                        } else {
                            theme.bg
                        })
                        .border_1()
                        .border_color(if has_conclusion {
                            aside_border
                        } else {
                            theme.line
                        })
                        .when(has_conclusion, |btn| {
                            btn.cursor_pointer()
                                .hover(|s| s.bg(aside.opacity(0.22)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.cite_btw_conclusion_to_main_composer(cx);
                                }))
                        })
                        .when(!has_conclusion, |btn| btn.opacity(0.45))
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap(px(6.))
                        .child(
                            svg()
                                .path(IconName::ArrowUpRight.path())
                                .size(px(12.))
                                .text_color(if has_conclusion {
                                    aside
                                } else {
                                    theme.text_muted
                                }),
                        )
                        .child(
                            div()
                                .text_size(theme.fonts.meta())
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(if has_conclusion {
                                    aside
                                } else {
                                    theme.text_muted
                                })
                                .child("将结论引用回主会话"),
                        ),
                )
                // Secondary actions: return to queue + close & clear
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .id("btn-btw-return-queue")
                                .flex_1()
                                .h(px(26.))
                                .px(px(8.))
                                .rounded(theme.r_control)
                                .border_1()
                                .border_color(theme.line)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.set_btw_panel_mode(BtwPanelMode::Queue, window, cx);
                                }))
                                .child(
                                    div()
                                        .text_size(theme.fonts.meta())
                                        .text_color(theme.text_muted)
                                        .child("返回收集列表"),
                                ),
                        )
                        .child(
                            div()
                                .id("btn-btw-close-clear")
                                .flex_1()
                                .h(px(26.))
                                .px(px(8.))
                                .rounded(theme.r_control)
                                .border_1()
                                .border_color(theme.line)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.close_and_clear_btw_session(window, cx);
                                }))
                                .child(
                                    div()
                                        .text_size(theme.fonts.meta())
                                        .text_color(theme.text_muted)
                                        .child("关闭并清空"),
                                ),
                        ),
                ),
        )
}

fn render_btw_badge(theme: &GpuiTheme, label: &str, emphasize: bool) -> impl IntoElement {
    let aside = theme.aside_accent();
    let aside_soft = theme.aside_soft();
    let aside_border = theme.aside_border();
    div()
        .px(px(6.))
        .py(px(1.))
        .rounded(px(5.))
        .bg(if emphasize { aside_soft } else { theme.bg })
        .border_1()
        .border_color(if emphasize { aside_border } else { theme.line })
        .text_size(theme.fonts.meta())
        .text_color(if emphasize { aside } else { theme.text_muted })
        .child(label.to_string())
}
