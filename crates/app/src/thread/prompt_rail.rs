//! Left-docked magnetic Prompt Anchor Rail & anti-overflow hover preview popover (`WO-028`).
//!
//! 1:1 desktop GPUI implementation of the approved WO-025 prototype:
//! - Docked cleanly on the left edge of the conversation stream without encroaching on the 760px prose column.
//! - Displays only real user prompts (strictly excluding `thread watch` wake messages), including
//!   unloaded earlier history turns.
//! - Distinguishes four visual tick states (`Active`, `Loaded`, `Unloaded`, `LoadingTarget`) plus a
//!   subtle history-loaded boundary divider between the last unloaded and first loaded tick.
//! - Hovering a tick reveals a viewport-clamped preview card showing turn counter, timestamp,
//!   status badge, user prompt summary, and cleaned assistant reply summary (all typography >= 15px).

use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, ScrollHandle,
    StatefulInteractiveElement, Styled, div, prelude::FluentBuilder as _, px,
};
use workbench_core::model::{ThreadPromptAnchor, ThreadSummary, TranscriptItem};

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;

/// Minimum window viewport width (DIP) required to show the Prompt Anchor Rail (`WO-028`).
pub const PROMPT_RAIL_MIN_VIEWPORT_WIDTH: f32 = 820.0;
/// Minimum center thread-sheet width (DIP) ensuring the left gutter fits ticks without touching prose.
pub const PROMPT_RAIL_MIN_MAIN_WIDTH: f32 = 480.0;
/// Center thread-sheet width (DIP) above which the rail uses the generous 10 DIP left inset.
pub const PROMPT_RAIL_WIDE_MAIN_WIDTH: f32 = 820.0;
/// Interactive hit-target height per tick row (DIP).
pub const PROMPT_RAIL_TICK_ROW_HEIGHT: f32 = 16.0;
/// Vertical slot height reserved for the subtle history-loaded boundary divider (DIP).
pub const PROMPT_RAIL_BOUNDARY_HEIGHT: f32 = 9.0;
/// Maximum number of ticks shown before the rail switches to internal vertical scrolling.
pub const PROMPT_RAIL_MAX_UNSCROLLED_TICKS: usize = 28;
/// Outer vertical safety margin (DIP) used when clamping the hover preview card inside the viewport.
pub const PROMPT_RAIL_PREVIEW_MARGIN: f32 = 12.0;
/// Fixed hover preview card width (DIP, within SPEC 300–320 DIP).
pub const PROMPT_RAIL_PREVIEW_WIDTH: f32 = 312.0;
/// Rail interactive hit-strip width (DIP).
pub const PROMPT_RAIL_WIDTH: f32 = 28.0;
/// Vertical padding inside the scrollable tick track (top + bottom = 8 DIP).
const PROMPT_RAIL_TRACK_PAD_Y: f32 = 4.0;

/// Visual & behavioral state of one tick on the Prompt Anchor Rail (`WO-028`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptAnchorTickState {
    LoadingTarget,
    Active,
    Loaded,
    Unloaded,
}

impl PromptAnchorTickState {
    pub const fn badge_label(self) -> &'static str {
        match self {
            Self::LoadingTarget => "正在加载…",
            Self::Active => "当前位置",
            Self::Loaded => "已加载",
            Self::Unloaded => "未加载 · 点击加载",
        }
    }
}

/// Returns `true` when the Prompt Anchor Rail has at least one anchor and enough horizontal space
/// to dock cleanly on the left edge without obscuring the 760px prose column.
pub fn should_show_prompt_anchor_rail(
    anchor_count: usize,
    viewport_width: f32,
    main_width: f32,
) -> bool {
    anchor_count > 0
        && viewport_width.is_finite()
        && main_width.is_finite()
        && viewport_width >= PROMPT_RAIL_MIN_VIEWPORT_WIDTH
        && main_width >= PROMPT_RAIL_MIN_MAIN_WIDTH
}

/// Computes the left inset (DIP) for the rail strip based on center sheet width so ticks never
/// collide with transcript content even when both side panels are open.
pub fn prompt_rail_left_inset(main_width: f32) -> f32 {
    if main_width >= PROMPT_RAIL_WIDE_MAIN_WIDTH {
        10.0
    } else {
        4.0
    }
}

/// Returns `true` if `anchor` is currently loaded in `thread`'s resident transcript window.
pub fn is_prompt_anchor_loaded(anchor: &ThreadPromptAnchor, thread: &ThreadSummary) -> bool {
    if thread
        .transcript
        .iter()
        .any(|item| item.id() == anchor.item_id)
    {
        return true;
    }
    if let Some(earliest) = thread.earliest_loaded_seq {
        return anchor.item_seq >= earliest;
    }
    thread.archived_history_pages.is_empty() && !thread.has_older_history
}

/// Returns the index of the first loaded anchor strictly when at least one unloaded anchor precedes
/// it (`idx > 0`), marking where to draw the subtle "history loaded boundary" hairline.
pub fn first_loaded_anchor_index(
    anchors: &[ThreadPromptAnchor],
    thread: &ThreadSummary,
) -> Option<usize> {
    let first_loaded = anchors
        .iter()
        .position(|anchor| is_prompt_anchor_loaded(anchor, thread))?;
    (first_loaded > 0).then_some(first_loaded)
}

/// Resolves the single authoritative [`PromptAnchorTickState`] for one anchor tick.
pub fn resolve_prompt_anchor_tick_state(
    anchor: &ThreadPromptAnchor,
    is_loaded: bool,
    active_anchor_id: Option<&str>,
    pending_jump_item_id: Option<&str>,
) -> PromptAnchorTickState {
    if pending_jump_item_id == Some(anchor.item_id.as_str()) {
        PromptAnchorTickState::LoadingTarget
    } else if active_anchor_id == Some(anchor.item_id.as_str()) && is_loaded {
        PromptAnchorTickState::Active
    } else if is_loaded {
        PromptAnchorTickState::Loaded
    } else {
        PromptAnchorTickState::Unloaded
    }
}

/// Computes which prompt anchor corresponds to the current virtual-list scroll position (`WO-028`).
///
/// - When `is_at_bottom` is `true`, highlights the latest loaded user prompt.
/// - Otherwise picks the latest loaded user prompt whose raw transcript index is `<= top_transcript_index`
///   (falling back to the first loaded user prompt when scrolled above it).
pub fn compute_active_prompt_anchor_id(
    anchors: &[ThreadPromptAnchor],
    transcript: &[TranscriptItem],
    top_transcript_index: Option<usize>,
    is_at_bottom: bool,
) -> Option<String> {
    if anchors.is_empty() || transcript.is_empty() {
        return None;
    }

    let mut first_loaded_id: Option<&str> = None;
    let mut last_loaded_id: Option<&str> = None;
    let mut latest_at_or_before_top: Option<&str> = None;
    let top_ix = top_transcript_index.unwrap_or(0);

    for anchor in anchors {
        if let Some(raw_ix) = transcript
            .iter()
            .position(|item| item.id() == anchor.item_id)
        {
            if first_loaded_id.is_none() {
                first_loaded_id = Some(anchor.item_id.as_str());
            }
            last_loaded_id = Some(anchor.item_id.as_str());
            if raw_ix <= top_ix {
                latest_at_or_before_top = Some(anchor.item_id.as_str());
            }
        }
    }

    if is_at_bottom {
        return last_loaded_id.map(str::to_string);
    }

    latest_at_or_before_top
        .or(first_loaded_id)
        .map(str::to_string)
}

/// Computes `(rail_top, rail_max_height)` in DIP for vertically centering the tick rail inside
/// `viewport_height` while capping height to at most 28 ticks (or viewport minus breathing room).
pub fn compute_rail_layout_geometry(
    anchor_count: usize,
    has_loaded_boundary: bool,
    viewport_height: f32,
) -> (f32, f32) {
    let safe_vh = if viewport_height.is_finite() && viewport_height > 0.0 {
        viewport_height
    } else {
        480.0
    };
    let cap_by_ticks = PROMPT_RAIL_MAX_UNSCROLLED_TICKS as f32 * PROMPT_RAIL_TICK_ROW_HEIGHT
        + PROMPT_RAIL_TRACK_PAD_Y * 2.0
        + if has_loaded_boundary {
            PROMPT_RAIL_BOUNDARY_HEIGHT
        } else {
            0.0
        };
    let rail_max_height = (safe_vh - 48.0).clamp(96.0, cap_by_ticks.max(96.0));
    let content_height = anchor_count as f32 * PROMPT_RAIL_TICK_ROW_HEIGHT
        + PROMPT_RAIL_TRACK_PAD_Y * 2.0
        + if has_loaded_boundary {
            PROMPT_RAIL_BOUNDARY_HEIGHT
        } else {
            0.0
        };
    let visible_height = content_height.min(rail_max_height);
    let rail_top = ((safe_vh - visible_height) * 0.5).max(8.0);
    (rail_top, rail_max_height)
}

/// Computes the center Y coordinate (DIP, relative to the transcript container top) of tick `index`,
/// accounting for the optional history-loaded boundary divider and rail scroll offset.
pub fn compute_tick_center_y(
    rail_top: f32,
    index: usize,
    boundary_index: Option<usize>,
    scroll_offset_y: f32,
) -> f32 {
    let boundary_shift = if boundary_index.is_some_and(|b| index >= b) {
        PROMPT_RAIL_BOUNDARY_HEIGHT
    } else {
        0.0
    };
    rail_top
        + PROMPT_RAIL_TRACK_PAD_Y
        + index as f32 * PROMPT_RAIL_TICK_ROW_HEIGHT
        + boundary_shift
        + PROMPT_RAIL_TICK_ROW_HEIGHT * 0.5
        + scroll_offset_y
}

/// Clamps the hover preview card's `top` coordinate (DIP) so neither its top nor bottom edge ever
/// overflows the conversation stream viewport (`[margin, viewport_height - card_height - margin]`).
pub fn clamp_preview_card_top(
    tick_center_y: f32,
    card_height: f32,
    viewport_height: f32,
    margin: f32,
) -> f32 {
    let safe_margin = margin.max(0.0);
    let min_top = safe_margin;
    let max_top = (viewport_height - card_height - safe_margin).max(min_top);
    let desired = tick_center_y - card_height * 0.5;
    desired.clamp(min_top, max_top)
}

/// Render properties for the left-docked Prompt Anchor Rail and its hover preview card.
pub struct PromptAnchorRailProps<'a> {
    pub thread: &'a ThreadSummary,
    pub anchors: &'a [ThreadPromptAnchor],
    pub active_anchor_id: Option<&'a str>,
    pub hovered_index: Option<usize>,
    pub pending_jump_item_id: Option<&'a str>,
    pub viewport_width: f32,
    pub main_width: f32,
    pub transcript_viewport_height: f32,
    pub rail_scroll: &'a ScrollHandle,
}

/// Renders `(rail_element, optional_hover_preview_card)` as independent absolute overlays inside
/// the transcript container so empty left-gutter space never blocks scroll or text selection.
pub fn render_prompt_anchor_rail(
    theme: &GpuiTheme,
    props: PromptAnchorRailProps<'_>,
    cx: &mut Context<WorkbenchShell>,
) -> Option<(AnyElement, Option<AnyElement>)> {
    if !should_show_prompt_anchor_rail(props.anchors.len(), props.viewport_width, props.main_width)
    {
        return None;
    }

    let boundary_idx = first_loaded_anchor_index(props.anchors, props.thread);
    let (rail_top, rail_max_height) = compute_rail_layout_geometry(
        props.anchors.len(),
        boundary_idx.is_some(),
        props.transcript_viewport_height,
    );
    let rail_left = prompt_rail_left_inset(props.main_width);
    let hovered_index = props.hovered_index.filter(|&i| i < props.anchors.len());

    let mut tick_track = div()
        .id("prompt-anchor-rail-ticks")
        .w_full()
        .max_h(px(rail_max_height))
        .overflow_y_scroll()
        .track_scroll(props.rail_scroll)
        .py(px(PROMPT_RAIL_TRACK_PAD_Y))
        .flex()
        .flex_col();

    for (idx, anchor) in props.anchors.iter().enumerate() {
        if boundary_idx == Some(idx) {
            tick_track = tick_track.child(
                div()
                    .id("prompt-anchor-loaded-boundary")
                    .w_full()
                    .h(px(PROMPT_RAIL_BOUNDARY_HEIGHT))
                    .flex()
                    .items_center()
                    .child(
                        div()
                            .w(px(16.))
                            .h(px(1.))
                            .bg(theme.line_strong.opacity(0.75)),
                    ),
            );
        }

        let is_loaded = is_prompt_anchor_loaded(anchor, props.thread);
        let state = resolve_prompt_anchor_tick_state(
            anchor,
            is_loaded,
            props.active_anchor_id,
            props.pending_jump_item_id,
        );
        let is_hovered = hovered_index == Some(idx);
        let is_near = hovered_index.is_some_and(|h| h.abs_diff(idx) == 1);
        let anchor_for_click = anchor.clone();

        let tick_visual: AnyElement = match state {
            PromptAnchorTickState::LoadingTarget => div()
                .w(px(20.))
                .h(px(3.))
                .rounded_full()
                .bg(theme.signal_running)
                .into_any_element(),
            PromptAnchorTickState::Active => div()
                .w(px(20.))
                .h(px(3.))
                .rounded_full()
                .bg(theme.brand)
                .into_any_element(),
            PromptAnchorTickState::Loaded => {
                let (width, height, color) = if is_hovered {
                    (18.0, 3.0, theme.text)
                } else if is_near {
                    (15.0, 2.0, theme.text_muted)
                } else {
                    (12.0, 2.0, theme.text_faint.opacity(0.75))
                };
                div()
                    .w(px(width))
                    .h(px(height))
                    .rounded_full()
                    .bg(color)
                    .into_any_element()
            }
            PromptAnchorTickState::Unloaded => {
                let (seg_count, seg_w, opacity, color) = if is_hovered {
                    (3usize, 4.5, 0.92, theme.text)
                } else if is_near {
                    (2usize, 4.5, 0.72, theme.text_muted)
                } else {
                    (2usize, 3.0, 0.45, theme.text_faint)
                };
                let mut dashed = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.))
                    .opacity(opacity);
                for _ in 0..seg_count {
                    dashed = dashed.child(div().w(px(seg_w)).h(px(2.)).rounded_full().bg(color));
                }
                dashed.into_any_element()
            }
        };

        tick_track = tick_track.child(
            div()
                .id(("prompt-anchor-tick", idx))
                .w_full()
                .h(px(PROMPT_RAIL_TICK_ROW_HEIGHT))
                .flex()
                .flex_row()
                .items_center()
                .cursor_pointer()
                .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                    this.on_prompt_anchor_tick_hover(idx, *hovered, cx);
                }))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.jump_to_prompt_anchor(anchor_for_click.clone(), cx);
                }))
                .child(tick_visual),
        );
    }

    let rail_el = div()
        .id("prompt-anchor-rail")
        .absolute()
        .left(px(rail_left))
        .top(px(rail_top))
        .w(px(PROMPT_RAIL_WIDTH))
        .max_h(px(rail_max_height))
        .flex()
        .flex_col()
        .items_start()
        .child(tick_track)
        .into_any_element();

    let preview_card = hovered_index.and_then(|idx| {
        let anchor = props.anchors.get(idx)?;
        let is_loaded = is_prompt_anchor_loaded(anchor, props.thread);
        let state = resolve_prompt_anchor_tick_state(
            anchor,
            is_loaded,
            props.active_anchor_id,
            props.pending_jump_item_id,
        );
        let scroll_y = f32::from(props.rail_scroll.offset().y);
        let tick_center_y = compute_tick_center_y(rail_top, idx, boundary_idx, scroll_y);
        let has_reply = anchor
            .reply_preview
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        let estimated_height = if has_reply { 184.0 } else { 116.0 };
        let card_top = clamp_preview_card_top(
            tick_center_y,
            estimated_height,
            props.transcript_viewport_height,
            PROMPT_RAIL_PREVIEW_MARGIN,
        );
        let card_left = (rail_left + PROMPT_RAIL_WIDTH + 4.0).max(40.0);
        let card_width = PROMPT_RAIL_PREVIEW_WIDTH
            .min((props.main_width - card_left - 16.0).max(220.0));

        let (badge_bg, badge_fg) = match state {
            PromptAnchorTickState::LoadingTarget => {
                (theme.signal_running.opacity(0.16), theme.signal_running_ink)
            }
            PromptAnchorTickState::Active => (theme.brand.opacity(0.14), theme.accent_ink),
            PromptAnchorTickState::Loaded | PromptAnchorTickState::Unloaded => {
                (theme.inset, theme.text_muted)
            }
        };

        let prompt_text = if anchor.prompt_preview.trim().is_empty() {
            "（空提问）".to_string()
        } else {
            anchor.prompt_preview.clone()
        };

        Some(
            div()
                .id("prompt-anchor-preview-card")
                .absolute()
                .left(px(card_left))
                .top(px(card_top))
                .w(px(card_width))
                .px(px(14.))
                .py(px(12.))
                .rounded(theme.r_shell)
                .bg(theme.floating)
                .border_1()
                .border_color(theme.line_strong)
                .shadow(theme.sh_floating.clone())
                .overflow_hidden()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
                        .w_full()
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
                                .gap(px(8.))
                                .min_w(px(0.))
                                .child(
                                    div()
                                        .font_features(theme.tabular_nums())
                                        .text_size(px(theme.typo.caption_size))
                                        .line_height(px(theme.typo.caption_line_height))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.brand)
                                        .whitespace_nowrap()
                                        .child(format!(
                                            "#{} / {}",
                                            anchor.turn_index,
                                            props.anchors.len()
                                        )),
                                )
                                .when(!anchor.timestamp.trim().is_empty(), |meta| {
                                    meta.child(
                                        div()
                                            .font_features(theme.tabular_nums())
                                            .text_size(px(theme.typo.caption_size))
                                            .line_height(px(theme.typo.caption_line_height))
                                            .text_color(theme.text_faint)
                                            .whitespace_nowrap()
                                            .child(anchor.timestamp.clone()),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .px(px(7.))
                                .py(px(2.))
                                .rounded(theme.r_control)
                                .bg(badge_bg)
                                .text_size(px(theme.typo.caption_size))
                                .line_height(px(theme.typo.caption_line_height))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(badge_fg)
                                .whitespace_nowrap()
                                .flex_shrink_0()
                                .child(state.badge_label()),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .text_size(px(theme.typo.ui_size))
                        .line_height(px(theme.typo.ui_line_height))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .line_clamp(2)
                        .overflow_hidden()
                        .child(prompt_text),
                )
                .when_some(
                    anchor
                        .reply_preview
                        .as_deref()
                        .filter(|s| !s.trim().is_empty()),
                    |card, reply| {
                        card.child(
                            div()
                                .w_full()
                                .text_size(px(theme.typo.ui_sm_size))
                                .line_height(px(theme.typo.ui_sm_line_height))
                                .text_color(theme.text_muted)
                                .line_clamp(3)
                                .overflow_hidden()
                                .child(reply.to_string()),
                        )
                    },
                )
                .into_any_element(),
        )
    });

    Some((rail_el, preview_card))
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_core::model::{HarnessKind, ThreadRunState, TurnMetrics};

    fn make_anchor(seq: i64, id: &str, turn_index: usize) -> ThreadPromptAnchor {
        ThreadPromptAnchor {
            item_seq: seq,
            item_id: id.to_string(),
            turn_index,
            prompt_preview: format!("第 {turn_index} 轮提问"),
            reply_preview: Some(format!("第 {turn_index} 轮回复摘要")),
            timestamp: "10:00".to_string(),
        }
    }

    fn make_thread(
        transcript: Vec<TranscriptItem>,
        earliest_loaded_seq: Option<i64>,
        has_older_history: bool,
    ) -> ThreadSummary {
        ThreadSummary {
            id: "thr-rail-test".to_string(),
            workspace_id: "ws-1".to_string(),
            title: "标尺测试会话".to_string(),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::Idle,
            updated_label: "刚刚".to_string(),
            updated_at_ms: 0,
            turn_metrics: TurnMetrics::default(),
            pending_interactions: Vec::new(),
            transcript,
            archived_history_pages: Vec::new(),
            total_transcript_items: 0,
            earliest_loaded_seq,
            has_older_history,
            transcript_loaded: true,
            turn_changes: Vec::new(),
            has_unread_changes: false,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            permission_mode: None,
        }
    }

    #[test]
    fn wo028_rail_visibility_and_loaded_boundary_detection() {
        assert!(!should_show_prompt_anchor_rail(0, 1440.0, 960.0));
        assert!(!should_show_prompt_anchor_rail(5, 780.0, 740.0));
        assert!(!should_show_prompt_anchor_rail(5, 1280.0, 420.0));
        assert!(should_show_prompt_anchor_rail(5, 1280.0, 540.0));
        assert!(should_show_prompt_anchor_rail(5, 1440.0, 960.0));
        assert_eq!(prompt_rail_left_inset(960.0), 10.0);
        assert_eq!(prompt_rail_left_inset(680.0), 4.0);

        let anchors = vec![
            make_anchor(1, "u-1", 1),
            make_anchor(3, "u-2", 2),
            make_anchor(5, "u-3", 3),
            make_anchor(7, "u-4", 4),
        ];
        let thread = make_thread(
            vec![
                TranscriptItem::user("u-3", "第 3 轮提问", "10:02"),
                TranscriptItem::assistant("a-3", "第 3 轮回复", "10:02", false),
                TranscriptItem::user("u-4", "第 4 轮提问", "10:03"),
                TranscriptItem::assistant("a-4", "第 4 轮回复", "10:03", false),
            ],
            Some(5),
            true,
        );

        assert!(!is_prompt_anchor_loaded(&anchors[0], &thread));
        assert!(!is_prompt_anchor_loaded(&anchors[1], &thread));
        assert!(is_prompt_anchor_loaded(&anchors[2], &thread));
        assert!(is_prompt_anchor_loaded(&anchors[3], &thread));
        assert_eq!(first_loaded_anchor_index(&anchors, &thread), Some(2));

        // When all anchors are loaded, no boundary divider should be shown.
        let full_thread = make_thread(
            vec![
                TranscriptItem::user("u-1", "第 1 轮提问", "10:00"),
                TranscriptItem::user("u-2", "第 2 轮提问", "10:01"),
                TranscriptItem::user("u-3", "第 3 轮提问", "10:02"),
                TranscriptItem::user("u-4", "第 4 轮提问", "10:03"),
            ],
            Some(1),
            false,
        );
        assert_eq!(first_loaded_anchor_index(&anchors, &full_thread), None);
    }

    #[test]
    fn wo028_active_anchor_tracks_scroll_position_and_tail_state() {
        let anchors = vec![
            make_anchor(1, "u-1", 1),
            make_anchor(3, "u-2", 2),
            make_anchor(5, "u-3", 3),
            make_anchor(7, "u-4", 4),
        ];
        let transcript = vec![
            TranscriptItem::system_notice("sys-0", "已截断更早历史", "10:01"),
            TranscriptItem::user("u-3", "第 3 轮提问", "10:02"),
            TranscriptItem::assistant("a-3", "第 3 轮回复", "10:02", false),
            TranscriptItem::user("u-4", "第 4 轮提问", "10:03"),
            TranscriptItem::assistant("a-4", "第 4 轮回复", "10:03", false),
        ];

        // At bottom -> always highlights the last loaded prompt anchor.
        assert_eq!(
            compute_active_prompt_anchor_id(&anchors, &transcript, Some(1), true).as_deref(),
            Some("u-4")
        );
        // Scrolled to system notice above first loaded prompt -> falls back to first loaded prompt.
        assert_eq!(
            compute_active_prompt_anchor_id(&anchors, &transcript, Some(0), false).as_deref(),
            Some("u-3")
        );
        // Scrolled to assistant reply of turn 3 (raw index 2) -> active remains u-3.
        assert_eq!(
            compute_active_prompt_anchor_id(&anchors, &transcript, Some(2), false).as_deref(),
            Some("u-3")
        );
        // Scrolled to turn 4 user message (raw index 3) -> active advances to u-4.
        assert_eq!(
            compute_active_prompt_anchor_id(&anchors, &transcript, Some(3), false).as_deref(),
            Some("u-4")
        );

        // LoadingTarget takes precedence over Unloaded / Active.
        assert_eq!(
            resolve_prompt_anchor_tick_state(&anchors[0], false, Some("u-4"), Some("u-1")),
            PromptAnchorTickState::LoadingTarget
        );
        assert_eq!(
            resolve_prompt_anchor_tick_state(&anchors[3], true, Some("u-4"), None),
            PromptAnchorTickState::Active
        );
        assert_eq!(
            resolve_prompt_anchor_tick_state(&anchors[2], true, Some("u-4"), None),
            PromptAnchorTickState::Loaded
        );
        assert_eq!(
            resolve_prompt_anchor_tick_state(&anchors[1], false, Some("u-4"), None),
            PromptAnchorTickState::Unloaded
        );
    }

    #[test]
    fn wo028_preview_card_top_clamps_within_viewport_bounds() {
        let vh = 560.0;
        let card_h = 184.0;
        let margin = PROMPT_RAIL_PREVIEW_MARGIN;

        // Tick near very top -> clamped to top margin.
        assert_eq!(clamp_preview_card_top(20.0, card_h, vh, margin), margin);

        // Tick near very bottom -> clamped so bottom stays inside viewport - margin.
        let max_top = vh - card_h - margin;
        assert_eq!(clamp_preview_card_top(540.0, card_h, vh, margin), max_top);

        // Tick in the middle -> centered directly on tick.
        assert_eq!(
            clamp_preview_card_top(280.0, card_h, vh, margin),
            280.0 - card_h * 0.5
        );

        // Tiny viewport shorter than card -> never panics, pins cleanly to margin.
        assert_eq!(clamp_preview_card_top(60.0, card_h, 120.0, margin), margin);

        // Rail geometry caps height for > 28 ticks and preserves boundary offset math.
        let (rail_top, rail_max_h) = compute_rail_layout_geometry(40, true, 720.0);
        assert!(rail_top >= 8.0);
        assert!(rail_max_h <= 28.0 * PROMPT_RAIL_TICK_ROW_HEIGHT + 20.0);
        let y_before = compute_tick_center_y(rail_top, 4, Some(5), 0.0);
        let y_after = compute_tick_center_y(rail_top, 5, Some(5), 0.0);
        assert!((y_after - y_before - (PROMPT_RAIL_TICK_ROW_HEIGHT + PROMPT_RAIL_BOUNDARY_HEIGHT)).abs() < 0.01);
    }
}
