//! Active-thread `TextViewState` cache, streaming `push_str` synchronization,
//! cross-block / cross-message selection inspection, persistent `RangeHighlight` syncing,
//! floating "添加批注" button & input popover, and cache eviction on thread switch (`V3-11`).

use std::collections::HashMap;
use std::ops::Range;

use gpui::{
    App, AppContext as _, Bounds, Context, Entity, Hsla, InteractiveElement, IntoElement,
    MouseButton, ParentElement, Pixels, Point, SharedString, StatefulInteractiveElement, Styled,
    Window, div, point, prelude::FluentBuilder as _, px, svg,
};
use gpui_base::{ElementExt as _, GlobalState, TextSelection};
use gpui_component::input::{Input, InputState};
use gpui_component::text::{CaretAffinity, RangeHighlight, TextViewState};
use gpui_kit_assets::IconName;
use workbench_core::model::{
    AnchorLinkifiedMarkdown, AnnotationSourceSpan, DraftAnnotation, ThreadSummary, TranscriptItem,
    linkify_annotation_anchors_markdown,
};

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;

/// Cached `TextViewState` and source-to-display offset map for one message in the active thread.
pub struct CachedMessageTextView {
    pub state: Entity<TextViewState>,
    pub raw_content: String,
    pub linkified: AnchorLinkifiedMarkdown,
    pub is_streaming: bool,
    pub applied_highlight_sig: Vec<(usize, usize, u8)>,
}

/// Snapshot of a completed-message selection eligible for creating a new inline annotation.
#[derive(Debug, Clone, PartialEq)]
pub struct AnnotatableSelection {
    pub target_item_id: String,
    pub source_range: Range<usize>,
    pub extra_ranges: Vec<AnnotationSourceSpan>,
    pub quote: String,
    pub anchor_point: Point<Pixels>,
}

/// Open state of the floating inline annotation input popover.
#[derive(Debug, Clone)]
pub struct PendingAnnotationPopover {
    pub editing_annotation_id: Option<String>,
    pub target_item_id: String,
    pub source_range: Range<usize>,
    pub extra_ranges: Vec<AnnotationSourceSpan>,
    pub quote: String,
    pub anchor_point: Point<Pixels>,
}

/// Per-active-thread cache of `Entity<TextViewState>` instances.
///
/// Strictly evicted whenever switching threads (in lockstep with
/// `WorkbenchStore::evict_inactive_thread_caches`) so inactive threads hold zero GPUI text-view
/// entities or highlight caches in memory.
#[derive(Default)]
pub struct TranscriptTextViewCache {
    active_thread_id: Option<String>,
    entries: HashMap<String, CachedMessageTextView>,
}

impl TranscriptTextViewCache {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, item_id: &str) -> Option<&CachedMessageTextView> {
        self.entries.get(item_id)
    }

    /// Releases every cached `Entity<TextViewState>` when switching threads (or entering empty
    /// state), guaranteeing zero leaks across repeated thread switches (`V3-11`).
    pub fn evict_for_thread_switch(&mut self, next_thread_id: Option<String>) -> usize {
        let evicted = self.entries.len();
        self.entries.clear();
        self.active_thread_id = next_thread_id;
        evicted
    }

    /// Drops cached entries whose message IDs are no longer in `thread` (for example after resync).
    pub fn retain_thread_items(&mut self, thread: &ThreadSummary) {
        if self.active_thread_id.as_deref() != Some(thread.id.as_str()) {
            self.entries.clear();
            self.active_thread_id = Some(thread.id.clone());
            return;
        }
        self.entries
            .retain(|id, _| thread.transcript.iter().any(|item| item.id() == id.as_str()));
    }

    /// Appends a streaming delta directly via `TextViewState::push_str` without rebuilding the
    /// entity or reparsing earlier blocks from scratch.
    pub fn push_stream_delta(&mut self, item_id: &str, delta: &str, cx: &mut App) -> bool {
        if delta.is_empty() {
            return false;
        }
        let Some(entry) = self.entries.get_mut(item_id) else {
            return false;
        };
        entry.raw_content.push_str(delta);
        entry.linkified.display.push_str(delta);
        entry.is_streaming = true;
        entry.state.update(cx, |tv, cx| {
            tv.push_str(delta, cx);
        });
        true
    }

    /// Lazily creates or updates the `Entity<TextViewState>` for one message in the active thread.
    ///
    /// - Streaming appends call `TextViewState::push_str` (zero full rebuild).
    /// - Finalized assistant messages with valid `[#N]` anchors rewrite only prose anchor tokens
    ///   while keeping exact bidirectional byte-offset mapping for highlights and selections.
    pub fn ensure_message(
        &mut self,
        thread_id: &str,
        item_id: &str,
        raw_content: &str,
        is_streaming: bool,
        anchor_max_index: usize,
        cx: &mut App,
    ) -> Entity<TextViewState> {
        if self.active_thread_id.as_deref() != Some(thread_id) {
            self.entries.clear();
            self.active_thread_id = Some(thread_id.to_string());
        }

        let effective_anchor_max = if is_streaming { 0 } else { anchor_max_index };

        if let Some(entry) = self.entries.get_mut(item_id) {
            // Fast path: unchanged raw content and streaming/anchor status.
            if entry.raw_content == raw_content && entry.is_streaming == is_streaming {
                if effective_anchor_max == 0 && entry.linkified.edits.is_empty() {
                    return entry.state.clone();
                }
                let expected =
                    linkify_annotation_anchors_markdown(raw_content, item_id, effective_anchor_max);
                if expected.display == entry.linkified.display {
                    return entry.state.clone();
                }
                entry.linkified = expected;
                entry.applied_highlight_sig.clear();
                let next_display = entry.linkified.display.clone();
                entry.state.update(cx, |tv, cx| {
                    tv.set_text(&next_display, cx);
                });
                return entry.state.clone();
            }

            // Streaming append fast path: extend incrementally via `push_str`.
            if is_streaming
                && entry.linkified.edits.is_empty()
                && !entry.raw_content.is_empty()
                && let Some(delta) = raw_content.strip_prefix(entry.raw_content.as_str())
            {
                entry.raw_content.push_str(delta);
                entry.linkified.display.push_str(delta);
                entry.is_streaming = true;
                entry.state.update(cx, |tv, cx| {
                    tv.push_str(delta, cx);
                });
                return entry.state.clone();
            }

            // Full update (e.g., stream finished and anchors became eligible, or text replaced).
            let next_linkified =
                linkify_annotation_anchors_markdown(raw_content, item_id, effective_anchor_max);
            let display_changed = next_linkified.display != entry.linkified.display;
            entry.raw_content = raw_content.to_string();
            entry.is_streaming = is_streaming;
            entry.linkified = next_linkified;
            if display_changed {
                entry.applied_highlight_sig.clear();
                let next_display = entry.linkified.display.clone();
                entry.state.update(cx, |tv, cx| {
                    tv.set_text(&next_display, cx);
                });
            }
            return entry.state.clone();
        }

        let linkified =
            linkify_annotation_anchors_markdown(raw_content, item_id, effective_anchor_max);
        let initial_display = linkified.display.clone();
        let state = cx.new(|cx| {
            TextViewState::markdown(&initial_display, cx)
                .selectable(true)
                .hit_testable(true)
        });
        self.entries.insert(
            item_id.to_string(),
            CachedMessageTextView {
                state: state.clone(),
                raw_content: raw_content.to_string(),
                linkified,
                is_streaming,
                applied_highlight_sig: Vec::new(),
            },
        );
        state
    }

    /// Synchronizes persistent `RangeHighlight` overlays across all cached `TextViewState` entries
    /// for unsent draft annotations, submitted thread annotations, and an optional active search
    /// jump match highlight (`V3-11` / `V3-16`).
    pub fn sync_range_highlights(
        &mut self,
        thread: &ThreadSummary,
        draft_annotations: &[DraftAnnotation],
        focused_annotation_id: Option<&str>,
        search_highlight: Option<(&str, Range<usize>)>,
        theme: &GpuiTheme,
        cx: &mut App,
    ) {
        if self.active_thread_id.as_deref() != Some(thread.id.as_str()) {
            return;
        }

        // Collect desired source highlights keyed by target_item_id: (source_start, source_end, kind).
        // kind: 0 = submitted, 1 = draft, 2 = focused annotation jump, 3 = full-text search jump.
        type PendingHighlight = (Range<usize>, u8, Hsla);
        let mut by_item: HashMap<&str, Vec<PendingHighlight>> = HashMap::new();

        for item in &thread.transcript {
            if let TranscriptItem::UserMessage { annotations, .. } = item {
                for ann in annotations {
                    let is_focused = focused_annotation_id == Some(ann.id.as_str());
                    let (kind, color) = if is_focused {
                        (2, theme.annotation_focused_highlight())
                    } else {
                        (0, theme.annotation_submitted_highlight())
                    };
                    for (tid, range) in ann.all_spans() {
                        if range.start < range.end {
                            by_item.entry(tid).or_default().push((range, kind, color));
                        }
                    }
                }
            }
        }

        for ann in draft_annotations {
            let is_focused = focused_annotation_id == Some(ann.id.as_str());
            let (kind, color) = if is_focused {
                (2, theme.annotation_focused_highlight())
            } else {
                (1, theme.annotation_draft_highlight())
            };
            for (tid, range) in ann.all_spans() {
                if range.start < range.end {
                    by_item.entry(tid).or_default().push((range, kind, color));
                }
            }
        }

        if let Some((target_item_id, range)) = search_highlight
            && range.start < range.end
        {
            by_item
                .entry(target_item_id)
                .or_default()
                .push((range, 3, theme.search_match_highlight()));
        }

        for (item_id, entry) in &mut self.entries {
            if entry.is_streaming {
                if !entry.applied_highlight_sig.is_empty() {
                    entry.applied_highlight_sig.clear();
                    entry.state.update(cx, |tv, cx| tv.clear_range_highlights(cx));
                }
                continue;
            }

            let desired = by_item.get(item_id.as_str());
            let next_sig: Vec<(usize, usize, u8)> = desired
                .map(|list| list.iter().map(|(r, k, _)| (r.start, r.end, *k)).collect())
                .unwrap_or_default();

            if next_sig == entry.applied_highlight_sig {
                continue;
            }

            if next_sig.is_empty() {
                entry.applied_highlight_sig.clear();
                entry.state.update(cx, |tv, cx| tv.clear_range_highlights(cx));
                continue;
            }

            let desired = desired.expect("non-empty signature implies desired list");
            let linkified = &entry.linkified;
            let applied = entry.state.update(cx, |tv, cx| {
                let rendered = tv.rendered_text();
                let mut highlights = Vec::with_capacity(desired.len());
                for (raw_range, _kind, color) in desired {
                    let display_range = linkified.raw_to_display_range(raw_range.clone());
                    if let Some(rendered_range) = rendered.range_for_source(display_range) {
                        highlights.push(RangeHighlight::new(rendered_range, *color));
                    }
                }
                if highlights.is_empty() {
                    tv.clear_range_highlights(cx);
                    false
                } else {
                    tv.set_range_highlights(highlights, cx).is_ok()
                }
            });

            if applied {
                entry.applied_highlight_sig = next_sig;
            } else {
                entry.applied_highlight_sig.clear();
            }
        }
    }

    /// Calls `TextViewState::reveal_range` on `item_id` for the given raw Markdown source range.
    pub fn reveal_source_range(
        &self,
        item_id: &str,
        raw_source_range: Range<usize>,
        cx: &mut App,
    ) -> bool {
        let Some(entry) = self.entries.get(item_id) else {
            return false;
        };
        let display_range = entry.linkified.raw_to_display_range(raw_source_range);
        entry.state.update(cx, |tv, cx| {
            let rendered = tv.rendered_text();
            if let Some(rendered_range) = rendered.range_for_source(display_range) {
                tv.reveal_range(rendered_range, cx).is_ok()
            } else if !rendered.is_empty() {
                tv.reveal_range(0..0, cx).is_ok()
            } else {
                false
            }
        })
    }

    /// Inspects the current window-level `TextSelection` across cached `TextViewState`s in
    /// document order and returns an [`AnnotatableSelection`] if and only if:
    /// - A non-empty selection exists and pointer dragging has settled (`!is_selecting()`);
    /// - Every participating message is finalized (`!is_streaming`);
    /// - At least one participating message exposes a valid `selected_source_range()`.
    pub fn inspect_annotatable_selection(
        &self,
        thread: &ThreadSummary,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<AnnotatableSelection> {
        if self.active_thread_id.as_deref() != Some(thread.id.as_str()) {
            return None;
        }
        if !TextSelection::has_selection(window, cx) {
            return None;
        }

        // Wait until the drag gesture ends before showing the floating button.
        if self.entries.values().any(|e| e.state.read(cx).is_selecting()) {
            return None;
        }

        let mut selected_spans: Vec<(String, Range<usize>, Option<Bounds<Pixels>>)> = Vec::new();
        let mut fallback_quotes: Vec<String> = Vec::new();

        for item in &thread.transcript {
            let (item_id, is_streaming) = match item {
                TranscriptItem::AssistantMessage {
                    id, is_streaming, ..
                } => (id.as_str(), *is_streaming),
                TranscriptItem::UserMessage { id, .. } => (id.as_str(), false),
                _ => continue,
            };

            let Some(entry) = self.entries.get(item_id) else {
                continue;
            };
            let tv = entry.state.read(cx);
            let Some(display_range) = tv.selected_source_range() else {
                continue;
            };
            let selected_piece = tv.selected_text();
            if selected_piece.trim().is_empty() {
                continue;
            }

            // Hard V3-11 rule: NEVER allow annotating a streaming (unfinished) reply.
            if is_streaming || entry.is_streaming {
                return None;
            }

            let caret_bounds = tv
                .bounds_for_source_offset(display_range.end, CaretAffinity::Upstream)
                .or_else(|| {
                    tv.bounds_for_source_offset(display_range.start, CaretAffinity::Downstream)
                })
                .or_else(|| {
                    let b = tv.bounds();
                    (!b.is_empty()).then_some(b)
                });
            let raw_range = entry
                .linkified
                .display_to_raw_range(display_range, entry.raw_content.len());
            if raw_range.start >= raw_range.end {
                continue;
            }
            selected_spans.push((item_id.to_string(), raw_range, caret_bounds));
            fallback_quotes.push(selected_piece);
        }

        if selected_spans.is_empty() {
            return None;
        }

        let window_quote = TextSelection::selected_text(window, cx);
        let quote = if !window_quote.trim().is_empty() {
            window_quote.trim().to_string()
        } else {
            fallback_quotes.join("\n").trim().to_string()
        };
        if quote.is_empty() {
            return None;
        }

        let anchor_bounds = selected_spans
            .iter()
            .rev()
            .find_map(|(_, _, b)| *b)
            .or_else(|| selected_spans.first().and_then(|(_, _, b)| *b))?;
        let anchor_point = point(anchor_bounds.origin.x, anchor_bounds.origin.y);

        let mut iter = selected_spans.into_iter();
        let (target_item_id, source_range, _) = iter.next()?;
        let extra_ranges = iter
            .map(|(tid, range, _)| AnnotationSourceSpan {
                target_item_id: tid,
                source_start: range.start,
                source_end: range.end,
            })
            .collect();

        Some(AnnotatableSelection {
            target_item_id,
            source_range,
            extra_ranges,
            quote,
            anchor_point,
        })
    }
}

/// Renders the floating "添加批注" capsule positioned near the active text selection.
pub fn render_floating_annotate_button(
    theme: &GpuiTheme,
    selection: &AnnotatableSelection,
    viewport_width: f32,
    viewport_height: f32,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    const BTN_W: f32 = 104.0;
    const BTN_H: f32 = 30.0;
    let x = (f32::from(selection.anchor_point.x) + 8.0)
        .clamp(16.0, (viewport_width - BTN_W - 16.0).max(16.0));
    let raw_y = f32::from(selection.anchor_point.y) - BTN_H - 10.0;
    let y = if raw_y >= 56.0 {
        raw_y
    } else {
        (f32::from(selection.anchor_point.y) + 26.0)
            .clamp(56.0, (viewport_height - BTN_H - 16.0).max(56.0))
    };
    let captured = selection.clone();

    div()
        .id("floating-add-annotation-btn")
        .absolute()
        .left(px(x))
        .top(px(y))
        .h(px(BTN_H))
        .px(px(11.))
        .rounded(theme.r_control)
        .bg(theme.floating)
        .border_1()
        .border_color(theme.line_strong)
        .shadow(theme.sh_floating.clone())
        .cursor_pointer()
        .hover(|s| s.bg(theme.hover))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.))
        // Prevent TextSelectionLayer from clearing the active selection on mouse-down.
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            GlobalState::suppress_text_selection(cx);
            cx.stop_propagation();
        })
        .on_click(cx.listener(move |this, _, window, cx| {
            cx.stop_propagation();
            this.open_annotation_popover_from_selection(captured.clone(), window, cx);
        }))
        .child(
            svg()
                .path(IconName::Pencil.path())
                .size(px(12.))
                .text_color(theme.text),
        )
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .child("添加批注"),
        )
        .keep_text_selection("keep-floating-add-annotation-btn")
}

/// Renders the floating inline annotation input popover for creating or editing a draft annotation.
pub fn render_annotation_popover(
    theme: &GpuiTheme,
    popover: &PendingAnnotationPopover,
    input: &Entity<InputState>,
    viewport_width: f32,
    viewport_height: f32,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    const POP_W: f32 = 340.0;
    const POP_H: f32 = 152.0;
    let x = (f32::from(popover.anchor_point.x) - 24.0)
        .clamp(16.0, (viewport_width - POP_W - 16.0).max(16.0));
    let raw_y = f32::from(popover.anchor_point.y) + 24.0;
    let y = if raw_y + POP_H <= viewport_height - 16.0 {
        raw_y.max(56.0)
    } else {
        (f32::from(popover.anchor_point.y) - POP_H - 12.0)
            .clamp(56.0, (viewport_height - POP_H - 16.0).max(56.0))
    };

    let quote_preview = {
        let collapsed = popover
            .quote
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let mut chars = collapsed.chars();
        let short: String = chars.by_ref().take(68).collect();
        if chars.next().is_some() {
            format!("「{short}…」")
        } else {
            format!("「{short}」")
        }
    };
    let is_editing = popover.editing_annotation_id.is_some();
    let can_confirm = !input.read(cx).value().trim().is_empty();

    div()
        .id("floating-annotation-popover")
        .absolute()
        .left(px(x))
        .top(px(y))
        .w(px(POP_W))
        .p(px(12.))
        .rounded(theme.r_shell)
        .bg(theme.floating)
        .border_1()
        .border_color(theme.line_strong)
        .shadow(theme.sh_floating.clone())
        .flex()
        .flex_col()
        .gap(px(8.))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            GlobalState::suppress_text_selection(cx);
            cx.stop_propagation();
        })
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .child(
                            svg()
                                .path(IconName::Pencil.path())
                                .size(px(12.))
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child(if is_editing { "编辑批注" } else { "添加行内批注" }),
                        ),
                )
                .child(
                    div()
                        .id("btn-close-annotation-popover")
                        .w(px(22.))
                        .h(px(22.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.cancel_annotation_popover(cx);
                        }))
                        .child(
                            svg()
                                .path(IconName::X.path())
                                .size(px(12.))
                                .text_color(theme.text_faint),
                        ),
                ),
        )
        .child(
            div()
                .px(px(8.))
                .py(px(5.))
                .rounded(theme.r_control)
                .bg(theme.inset)
                .border_l_2()
                .border_color(theme.signal_pending.opacity(0.75))
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_muted)
                .truncate()
                .child(quote_preview),
        )
        .child(
            div()
                .w_full()
                .px(px(8.))
                .py(px(4.))
                .rounded(theme.r_control)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line_strong)
                .text_size(px(theme.typo.ui_size))
                .child(
                    Input::new(input)
                        .appearance(false)
                        .bordered(false)
                        .text_size(px(theme.typo.ui_size)),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_end()
                .gap(px(6.))
                .child(
                    div()
                        .id("btn-cancel-annotation-popover")
                        .h(px(26.))
                        .px(px(10.))
                        .rounded(theme.r_control)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.cancel_annotation_popover(cx);
                        }))
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_muted)
                                .child("取消"),
                        ),
                )
                .child(
                    div()
                        .id("btn-confirm-annotation-popover")
                        .h(px(26.))
                        .px(px(11.))
                        .rounded(theme.r_control)
                        .bg(if can_confirm {
                            theme.ink
                        } else {
                            theme.raised
                        })
                        .when(can_confirm, |btn| {
                            btn.cursor_pointer().hover(|s| s.opacity(0.9))
                        })
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if can_confirm {
                                this.confirm_annotation_popover(window, cx);
                            }
                        }))
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(if can_confirm {
                                    theme.ink_fg
                                } else {
                                    theme.text_ghost
                                })
                                .child(if is_editing { "保存修改" } else { "确认批注" }),
                        ),
                ),
        )
        .keep_text_selection("keep-floating-annotation-popover")
}

/// Renders compact clickable anchor jump pills (e.g. `↩ #1`, `↩ #2`) under an assistant reply
/// whenever the reply actually cited matching annotation indices.
///
/// When the model (e.g. a smaller Pi model) omitted anchors, callers skip rendering this strip
/// altogether so normal Markdown reading stays completely clean and unaffected.
pub fn render_anchor_jump_pills(
    theme: &GpuiTheme,
    assistant_item_id: &str,
    referenced_indices: &[usize],
    annotations: &[DraftAnnotation],
    shell: gpui::WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    div()
        .id(SharedString::from(format!(
            "anchor-pills-{assistant_item_id}"
        )))
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(5.))
        .children(referenced_indices.iter().filter_map(|&num| {
            let ann = annotations.get(num.checked_sub(1)?)?;
            let preview = ann.compact_quote(16);
            let label = if preview.is_empty() {
                format!("↩ #{num}")
            } else {
                format!("↩ #{num} · {preview}")
            };
            let target_assistant_id = assistant_item_id.to_string();
            let shell = shell.clone();
            Some(
                div()
                    .id(SharedString::from(format!(
                        "btn-anchor-jump-{assistant_item_id}-{num}"
                    )))
                    .h(px(26.))
                    .px(px(7.))
                    .rounded(theme.r_chip)
                    .bg(theme.inset)
                    .border_1()
                    .border_color(theme.line)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover))
                    .flex()
                    .items_center()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        GlobalState::suppress_text_selection(cx);
                        cx.stop_propagation();
                    })
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        let _ = shell.update(cx, |this, cx| {
                            this.jump_to_message_annotation_anchor(&target_assistant_id, num, cx);
                        });
                    })
                    .child(
                        div()
                            .font_features(theme.tabular_nums())
                            .text_size(px(theme.typo.caption_size))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text_muted)
                            .child(label),
                    ),
            )
        }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::FontConfig;
    use std::sync::{Arc, Mutex};
    use workbench_core::model::{HarnessKind, ThreadRunState, TurnMetrics};
    use workbench_core::theme::ThemeMode;

    fn sample_thread(id: &str, items: Vec<TranscriptItem>) -> ThreadSummary {
        ThreadSummary {
            id: id.into(),
            workspace_id: "ws-1".into(),
            title: format!("Thread {id}"),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::Completed,
            updated_label: "刚刚".into(),
            updated_at_ms: 1000,
            turn_metrics: TurnMetrics::empty(),
            pending_interactions: Vec::new(),
            transcript: items,
            archived_history_pages: Vec::new(),
            total_transcript_items: 2,
            earliest_loaded_seq: Some(1),
            has_older_history: false,
            transcript_loaded: true,
            turn_changes: Vec::new(),
            has_unread_changes: false,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
        }
    }

    #[test]
    fn v3_11_text_view_cache_reuses_entity_on_stream_push_str_and_evicts_all_on_thread_switch() {
        let verified = Arc::new(Mutex::new(false));
        let verified_flag = Arc::clone(&verified);

        gpui_platform::headless().run(move |cx| {
            gpui_component::init(cx);
            let theme = GpuiTheme::new(ThemeMode::Light, FontConfig::detect(cx));
            let mut cache = TranscriptTextViewCache::default();

            // 1. Streaming assistant message: create once and append incrementally via `push_str`.
            let tv_stream = cache.ensure_message("thr-a", "msg-a-1", "第一段正文", true, 0, cx);
            let initial_entity_id = tv_stream.entity_id();

            assert!(cache.push_stream_delta("msg-a-1", "\n\n```rust\nfn main() {}\n```", cx));
            let tv_after_delta = cache.ensure_message(
                "thr-a",
                "msg-a-1",
                "第一段正文\n\n```rust\nfn main() {}\n```\n\n- 列表项一",
                true,
                0,
                cx,
            );
            assert_eq!(
                tv_after_delta.entity_id(),
                initial_entity_id,
                "streaming append must reuse the same Entity<TextViewState> via push_str"
            );

            // 2. Finalize message + add an assistant reply with `[#1]` anchor and a Pi weak-model reply without anchors.
            let final_md = "第一段正文\n\n```rust\nfn main() {}\n```\n\n- 列表项一";
            let _ = cache.ensure_message("thr-a", "msg-a-1", final_md, false, 0, cx);
            let _ = cache.ensure_message(
                "thr-a",
                "msg-a-2",
                "针对 [#1] 建议补充边界测试。",
                false,
                1,
                cx,
            );
            let _ = cache.ensure_message(
                "thr-a",
                "msg-pi-weak",
                "普通 Markdown 回复，未包含编号锚点。",
                false,
                1,
                cx,
            );
            assert_eq!(cache.len(), 3);
            assert_eq!(
                cache
                    .get("msg-a-2")
                    .expect("cached anchored reply")
                    .linkified
                    .referenced_indices,
                vec![1]
            );
            assert!(
                cache
                    .get("msg-pi-weak")
                    .expect("cached weak reply")
                    .linkified
                    .referenced_indices
                    .is_empty(),
                "weak-model reply without anchors must degrade cleanly with zero edits"
            );

            // 3. Persistent range highlight + reveal_range on finalized message.
            let ann = DraftAnnotation::new(
                "ann-ui-1",
                "msg-a-1",
                0.."第一段正文".len(),
                "第一段正文",
                "请补充说明",
            );
            let thread_a = sample_thread(
                "thr-a",
                vec![
                    TranscriptItem::assistant("msg-a-1", final_md, "10:00", false),
                    TranscriptItem::assistant("msg-a-2", "针对 [#1] 建议补充边界测试。", "10:01", false),
                ],
            );
            cache.sync_range_highlights(
                &thread_a,
                std::slice::from_ref(&ann),
                Some("ann-ui-1"),
                None,
                &theme,
                cx,
            );
            assert_eq!(
                cache
                    .get("msg-a-1")
                    .expect("cached msg-a-1")
                    .applied_highlight_sig
                    .len(),
                1
            );
            assert!(cache.reveal_source_range("msg-a-1", ann.primary_range(), cx));

            // 4. Thread switch MUST synchronously evict every cached `Entity<TextViewState>`.
            let evicted = cache.evict_for_thread_switch(Some("thr-b".into()));
            assert_eq!(evicted, 3);
            assert!(cache.is_empty());
            assert_eq!(cache.len(), 0);

            // 5. V3-17 right-panel `syntect` highlighter, Artifact annotation reuse, and preview cache eviction.
            crate::right_panel::files::verify_v3_17_headless_preview_and_cache_eviction(cx);

            // 6. V3-11 `ElementExt::keep_text_selection` compiles & attaches cleanly onto GPUI containers
            //    without panicking in headless context.
            use gpui_base::ElementExt as _;
            let _keep_btn = div()
                .id("probe-keep-btn")
                .child("添加批注")
                .keep_text_selection("keep-floating-add-annotation-btn");
            let _keep_pop = div()
                .id("probe-keep-popover")
                .child("批注框")
                .keep_text_selection("keep-floating-annotation-popover");

            *verified_flag.lock().unwrap() = true;
            cx.quit();
        });

        assert!(*verified.lock().unwrap(), "headless GPUI verification must execute");
    }
}
