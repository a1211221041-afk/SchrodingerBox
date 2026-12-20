//! Right-gutter prompt navigation. Only an explicit jump updates the workbench.
use gpui::{
    AnyElement, AppContext as _, Context, FocusHandle, InteractiveElement, IntoElement,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Task, WeakEntity,
    Window, div, prelude::FluentBuilder as _, px,
};
use std::{ops::Range, time::Duration};
use workbench_core::model::{ThreadPromptAnchor, ThreadSummary, TranscriptItem};

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;

const PROMPT_RAIL_MIN_VIEWPORT_WIDTH: f32 = 820.;
const PROMPT_RAIL_MIN_MAIN_WIDTH: f32 = 480.;
const HIT: f32 = 24.;
const PROMPT_RAIL_PREVIEW_MARGIN: f32 = 12.;
const PROMPT_RAIL_PREVIEW_WIDTH: f32 = 288.;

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
/// to dock cleanly in the right gutter without obscuring the reading column.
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

// The outside 4 DIP belong to the scrollbar. In a 784 DIP pane with the default
// 720 DIP reading column the center is exactly 16 DIP past the reading column.
pub(crate) fn rail_right(main_width: f32, content_width: f32) -> f32 {
    let gutter = ((main_width - content_width) / 2.).max(32.);
    gutter - (gutter - 16.).min(28.) - HIT / 2.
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
/// it (`idx > 0`). Older marks remain navigable via the history loader.
pub fn first_loaded_anchor_index(
    anchors: &[ThreadPromptAnchor],
    thread: &ThreadSummary,
) -> Option<usize> {
    let first_loaded = if let Some(seq) = thread.earliest_loaded_seq {
        let pos = anchors.partition_point(|anchor| anchor.item_seq < seq);
        (pos < anchors.len()).then_some(pos)?
    } else {
        anchors
            .iter()
            .position(|anchor| is_prompt_anchor_loaded(anchor, thread))?
    };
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

struct TickGroup {
    y: f32,
    range: Range<usize>,
}

// Sequence numbers include the intervening answers and tool calls, including
// those outside the resident history page.
fn tick_groups(anchors: &[ThreadPromptAnchor], height: f32) -> Vec<TickGroup> {
    let mut groups: Vec<TickGroup> = Vec::new();
    let Some(first) = anchors.first() else {
        return groups;
    };
    let span = anchors
        .last()
        .unwrap()
        .item_seq
        .saturating_sub(first.item_seq);
    for (i, a) in anchors.iter().enumerate() {
        let ratio = if span > 0 {
            a.item_seq.saturating_sub(first.item_seq) as f32 / span as f32
        } else {
            0.5
        };
        let y = (height - HIT).max(0.) * ratio.clamp(0., 1.);
        if let Some(prev) = groups.last_mut()
            && y - prev.y < HIT
        {
            prev.range.end = i + 1;
        } else {
            groups.push(TickGroup { y, range: i..i + 1 });
        }
    }
    groups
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

pub struct PromptAnchorRailProps<'a> {
    pub thread: &'a ThreadSummary,
    pub anchors: &'a [ThreadPromptAnchor],
    pub active_anchor_id: Option<&'a str>,
    pub pending_jump_item_id: Option<&'a str>,
    pub viewport_width: f32,
    pub main_width: f32,
    pub content_width: f32,
    pub transcript_viewport_height: f32,
}

struct PromptRailView {
    shell: WeakEntity<WorkbenchShell>,
    anchors: Vec<ThreadPromptAnchor>,
    active: Option<usize>,
    loading: Option<usize>,
    pending: Option<usize>,
    first_loaded: usize,
    height: f32,
    focus: Vec<FocusHandle>,
    preview: Option<usize>,
    requested: Option<usize>,
    delay: Option<Task<()>>,
}

pub fn render_prompt_anchor_rail(
    props: PromptAnchorRailProps<'_>,
    window: &mut Window,
    cx: &mut Context<WorkbenchShell>,
) -> Option<AnyElement> {
    if !should_show_prompt_anchor_rail(props.anchors.len(), props.viewport_width, props.main_width)
    {
        return None;
    }
    let shell = cx.weak_entity();
    // use_keyed_state observes its value on behalf of the owner. Keep a stable
    // handle in that slot, never the actual hover state.
    let slot = window.use_keyed_state(
        SharedString::from(format!("rail:{}", props.thread.id)),
        cx,
        |_, cx| {
            cx.new(|_| PromptRailView {
                shell,
                anchors: Vec::new(),
                active: None,
                loading: None,
                pending: None,
                first_loaded: 0,
                height: 0.,
                focus: Vec::new(),
                preview: None,
                requested: None,
                delay: None,
            })
        },
    );
    let view = slot.read(cx).clone();
    let height = (props.transcript_viewport_height - 24.).max(HIT);
    view.update(cx, |rail, _| {
        if rail.anchors != props.anchors {
            rail.anchors = props.anchors.to_vec();
            rail.delay = None;
            rail.requested = None;
            rail.preview = None;
        }
        let index =
            |id: Option<&str>| id.and_then(|id| props.anchors.iter().position(|a| a.item_id == id));
        rail.active = index(props.active_anchor_id);
        rail.loading = index(props.pending_jump_item_id);
        rail.pending = props
            .thread
            .transcript
            .iter()
            .rev()
            .find_map(|item| match item {
                TranscriptItem::Interaction { card, .. } if card.is_pending() => Some(item.id()),
                _ => None,
            })
            .and_then(|id| props.thread.find_transcript_item_index(id))
            .and_then(|ix| {
                props.thread.transcript[..ix]
                    .iter()
                    .rev()
                    .find_map(|item| match item {
                        TranscriptItem::UserMessage { id, .. } => index(Some(id)),
                        _ => None,
                    })
            });
        rail.first_loaded =
            first_loaded_anchor_index(props.anchors, props.thread).unwrap_or_else(|| {
                if is_prompt_anchor_loaded(&props.anchors[0], props.thread) {
                    0
                } else {
                    props.anchors.len()
                }
            });
        rail.height = height;
    });
    Some(
        div()
            .absolute()
            .right(px(rail_right(props.main_width, props.content_width)))
            .top(px(12.))
            .w(px(HIT))
            .h(px(height))
            .child(view)
            .into_any_element(),
    )
}

impl PromptRailView {
    fn show(&mut self, target: Option<usize>, cx: &mut Context<Self>) {
        self.requested = target;
        self.delay = None;
        if self.preview != target {
            self.preview = target;
            cx.notify();
        }
    }

    fn hover(&mut self, index: usize, over: bool, cx: &mut Context<Self>) {
        if !over && self.requested != Some(index) {
            return;
        }
        let target = over.then_some(index);
        if self.requested == target {
            return;
        }
        self.requested = target;
        self.delay = None;
        if target == self.preview {
            return;
        }
        self.delay = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(if over { 200 } else { 140 }))
                .await;
            let _ = weak.update(cx, |rail, cx| {
                if rail.requested == target {
                    rail.show(target, cx);
                }
            });
        }));
    }

    fn jump(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(anchor) = self.anchors.get(index).cloned() else {
            return;
        };
        self.show(None, cx);
        let _ = self
            .shell
            .update(cx, |shell, cx| shell.jump_to_prompt_anchor(anchor, cx));
    }
}

impl Render for PromptRailView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.global::<GpuiTheme>().clone();
        let groups = tick_groups(&self.anchors, self.height);
        self.focus
            .resize_with(groups.len(), || cx.focus_handle().tab_stop(true));
        let mut rail = div()
            .id("prompt-anchor-rail")
            .relative()
            .size_full()
            .on_key_down(cx.listener(|rail, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    rail.show(None, cx);
                    window.blur(cx);
                    cx.stop_propagation();
                }
            }));
        let mut preview = None;
        for (i, group) in groups.iter().enumerate() {
            let start = group.range.start;
            let contains = |ix: Option<usize>| ix.is_some_and(|ix| group.range.contains(&ix));
            let active = contains(self.active);
            let loading = contains(self.loading);
            let multiple = group.range.len() > 1;
            let color = if loading {
                theme.signal_running
            } else if active {
                theme.brand
            } else if group.range.end <= self.first_loaded {
                theme.text_faint.opacity(0.65)
            } else {
                theme.text_faint
            };
            let mark = || {
                div()
                    .w(px(if active { 12. } else { 6. }))
                    .h(px(if active { 2. } else { 1. }))
                    .bg(color)
            };
            if self.preview == Some(start)
                || (self.requested.is_none()
                    && self.focus[i].is_focused(window)
                    && window.last_input_was_keyboard())
            {
                preview = Some(group);
            }
            rail = rail.child(
                div()
                    .id(("prompt-anchor-tick", start))
                    .track_focus(&self.focus[i])
                    .absolute()
                    .top(px(group.y))
                    .size(px(HIT))
                    .rounded(px(5.))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover))
                    .focus_visible(|s| s.bg(theme.active))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(2.))
                    .on_hover(
                        cx.listener(move |rail, over: &bool, _, cx| rail.hover(start, *over, cx)),
                    )
                    .on_click(cx.listener(move |rail, _, _, cx| {
                        cx.stop_propagation();
                        if multiple {
                            rail.show(Some(start), cx);
                        } else {
                            rail.jump(start, cx);
                        }
                    }))
                    .child(mark())
                    .when(multiple, |el| el.child(mark()))
                    .when(contains(self.pending), |el| {
                        el.child(
                            div()
                                .absolute()
                                .right(px(0.))
                                .top(px(10.))
                                .size(px(4.))
                                .rounded_full()
                                .bg(theme.caution),
                        )
                    }),
            );
        }
        if let Some(group) = preview {
            let start = group.range.start;
            let multiple = group.range.len() > 1;
            let h = (if multiple {
                group.range.len() as f32 * 32. + 18.
            } else {
                90.
            })
            .min(self.height);
            let top = clamp_preview_card_top(
                group.y + HIT / 2.,
                h,
                self.height + 24.,
                PROMPT_RAIL_PREVIEW_MARGIN,
            ) - 12.;
            let mut card = div()
                .id(("prompt-anchor-preview", start))
                .absolute()
                .right(px(HIT + 4.))
                .top(px(top))
                .w(px(PROMPT_RAIL_PREVIEW_WIDTH))
                .h(px(h))
                .p(px(8.))
                .rounded(px(10.))
                .bg(theme.raised)
                .border_1()
                .border_color(theme.line_strong)
                .shadow(theme.sh_floating.clone())
                .overflow_y_scroll()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text)
                .on_hover(
                    cx.listener(move |rail, over: &bool, _, cx| rail.hover(start, *over, cx)),
                );
            for ix in group.range.clone() {
                let a = &self.anchors[ix];
                let state = resolve_prompt_anchor_tick_state(
                    a,
                    ix >= self.first_loaded,
                    self.active.map(|i| self.anchors[i].item_id.as_str()),
                    self.loading.map(|i| self.anchors[i].item_id.as_str()),
                );
                card = card.child(
                    div()
                        .id(("prompt-choose", ix))
                        .focusable()
                        .tab_stop(true)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .focus_visible(|s| s.bg(theme.active))
                        .px(px(5.))
                        .h(px(if multiple { 32. } else { 70. }))
                        .overflow_hidden()
                        .on_click(cx.listener(move |rail, _, _, cx| {
                            cx.stop_propagation();
                            rail.jump(ix, cx);
                        }))
                        .when(multiple, |el| {
                            el.line_height(px(32.))
                                .truncate()
                                .child(format!("#{}  {}", a.turn_index, a.prompt_preview))
                        })
                        .when(!multiple, |el| {
                            el.child(
                                div()
                                    .line_height(px(24.))
                                    .text_color(theme.text_muted)
                                    .child(format!(
                                        "第 {} 问 · {} · {}",
                                        a.turn_index,
                                        a.timestamp,
                                        state.badge_label()
                                    )),
                            )
                            .child(
                                div()
                                    .line_height(px(20.))
                                    .max_h(px(40.))
                                    .overflow_hidden()
                                    .child(a.prompt_preview.clone()),
                            )
                        }),
                );
            }
            rail = rail.child(card);
        }
        rail
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_core::model::{HarnessKind, ThreadRunState, TurnMetrics};

    #[test]
    fn wo037_gutter_geometry_and_dense_ticks_do_not_overlap() {
        assert_eq!(rail_right(912., 720.), 56.);
        assert_eq!(rail_right(784., 720.), 4.);
        assert_eq!(rail_right(540., 720.), 4.);
        // Dynamic content width keeps the rail clear of the reading track at max width and
        // hugged beside the prose column when narrowed.
        assert_eq!(rail_right(1192., 1128.), 4.);
        assert_eq!(rail_right(1192., 960.), 76.);
        assert_eq!(rail_right(1192., 520.), 296.);
        // At max content width (main_width - 64), rail left edge is at right = 28 <= gutter (32).
        for main_w in [784., 960., 1192., 1600.] {
            let max_content = main_w - 64.;
            let right_offset = rail_right(main_w, max_content);
            assert!(right_offset >= 4.);
            assert!(right_offset + HIT <= (main_w - max_content) / 2.);
        }
        let anchors: Vec<_> = (0..100)
            .map(|i| make_anchor(i, "a", i as usize + 1))
            .collect();
        let groups = tick_groups(&anchors, 400.);
        assert_eq!(groups.iter().map(|g| g.range.len()).sum::<usize>(), 100);
        assert!(groups.windows(2).all(|g| g[1].y - g[0].y >= 24.));
        assert!(groups.last().unwrap().y <= 376.);
    }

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
    }
}
