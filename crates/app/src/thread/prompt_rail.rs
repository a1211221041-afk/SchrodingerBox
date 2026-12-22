//! Right-edge compact clustered Prompt Anchor Rail with Dock-style fisheye wave hover (`WO-060`).
//! Only an explicit click/keyboard jump updates the workbench.
use gpui::{
    AnyElement, AppContext as _, Context, FocusHandle, FontWeight, Hsla, InteractiveElement,
    IntoElement, ParentElement, Render, Rgba, ScrollEvent, SharedString,
    StatefulInteractiveElement, Styled, WeakEntity, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_base::motion::Spring;
use std::{ops::Range, time::Duration};
use workbench_core::model::{ThreadPromptAnchor, ThreadSummary, TranscriptItem};

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;

const PROMPT_RAIL_MIN_VIEWPORT_WIDTH: f32 = 820.;
const PROMPT_RAIL_MIN_MAIN_WIDTH: f32 = 480.;
/// Resting interactive lane width (DIP), kept clear of the right content resizer (`wo_009`).
const HIT: f32 = 24.;
/// Right-edge inset bounds (DIP): 10 DIP breathing room on wide panes, tightening to 4 DIP
/// beside the scrollbar when the reading column is expanded to maximum width.
const RAIL_RIGHT_MIN: f32 = 4.;
const RAIL_RIGHT_EDGE: f32 = 10.;
/// Expanded hit lane width (DIP) while hovered so the full stretched wave bar remains clickable.
const WAVE_HIT_WIDTH: f32 = 34.;
/// Transparent right padding (DIP) on the preview card wrapper bridging the gap with zero dead zone.
const PREVIEW_BRIDGE_GAP: f32 = 8.;
const PROMPT_RAIL_PREVIEW_MARGIN: f32 = 12.;
const PROMPT_RAIL_PREVIEW_WIDTH: f32 = 288.;
const PROMPT_RAIL_PREVIEW_ESTIMATED_HEIGHT: f32 = 88.;

/// Fixed center-to-center vertical pitch (DIP) between adjacent ticks in the compact cluster.
pub(crate) const TICK_PITCH_DEFAULT: f32 = 11.;
/// Maximum visible ticks in one compact cluster before centered window slicing activates.
pub(crate) const MAX_VISIBLE_TICKS: usize = 36;
/// Vertical safety margin (DIP) reserved above and below the cluster for overflow cues.
const CLUSTER_VERTICAL_MARGIN: f32 = 24.;
/// Window shift step when scrolling the wheel or clicking overflow cues on >36-turn threads.
const OVERFLOW_WHEEL_STEP: isize = 6;
const OVERFLOW_CLICK_STEP: isize = 12;

/// Compact bar geometry constants (DIP) for resting & Dock-style fisheye wave states.
pub(crate) const TICK_WIDTH_REST: f32 = 10.;
pub(crate) const TICK_WIDTH_ACTIVE_REST: f32 = 14.;
pub(crate) const TICK_WIDTH_WAVE_0: f32 = 29.;
pub(crate) const TICK_WIDTH_WAVE_1: f32 = 21.;
pub(crate) const TICK_WIDTH_WAVE_2: f32 = 15.;
pub(crate) const TICK_THICKNESS_REST: f32 = 2.;
pub(crate) const TICK_THICKNESS_EMPHASIS: f32 = 2.5;

/// Critically-damped spring (`response = 140ms`, `damping = 1.0`, zero overshoot) driving bar
/// width transitions on hover; settles immediately to zero idle animation frames and snaps in
/// 0ms when `reduce_motion` is enabled via `with_travel(!theme.reduce_motion)`.
const WAVE_SPRING: Spring = Spring::new(Duration::from_millis(140))
    .with_damping(1.0)
    .with_epsilon(0.15);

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

/// Computes the rail's right inset (DIP) along the main conversation pane's right edge while
/// guaranteeing clearance from both the 4 DIP scrollbar track and the symmetric reading-column
/// resizer handle (`right_off = gutter - 4`, `wo_009`).
pub(crate) fn rail_right(main_width: f32, content_width: f32) -> f32 {
    let gutter = ((main_width - content_width) / 2.).max(32.);
    (gutter - (HIT + 4.)).clamp(RAIL_RIGHT_MIN, RAIL_RIGHT_EDGE)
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

/// Geometry of a single tick row inside the vertically centered compact cluster (`WO-060`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CompactTickSlot {
    pub anchor_index: usize,
    pub row_top: f32,
    pub row_height: f32,
    pub center_y: f32,
}

/// Complete compact cluster layout plan for one render pass (`WO-060`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CompactRailLayout {
    pub visible_range: Range<usize>,
    pub cluster_top: f32,
    pub cluster_height: f32,
    pub has_more_above: bool,
    pub has_more_below: bool,
    pub slots: Vec<CompactTickSlot>,
}

/// Clusters prompt ticks tightly around the vertical center of `available_height` with a fixed
/// `11 DIP` center-to-center pitch. When `total_anchors` exceeds either `MAX_VISIBLE_TICKS` (36)
/// or the viewport's safe vertical budget, slices a centered window around `focus_index` so ticks
/// never overflow or become too cramped to hit.
pub(crate) fn compute_compact_rail_layout(
    total_anchors: usize,
    available_height: f32,
    focus_index: Option<usize>,
) -> CompactRailLayout {
    let avail = if available_height.is_finite() {
        available_height.max(0.0)
    } else {
        0.0
    };
    if total_anchors == 0 || avail <= 0.0 {
        return CompactRailLayout {
            visible_range: 0..0,
            cluster_top: 0.0,
            cluster_height: 0.0,
            has_more_above: false,
            has_more_below: false,
            slots: Vec::new(),
        };
    }

    let (pitch, max_by_height) = if avail < TICK_PITCH_DEFAULT {
        (avail.max(1.0), 1usize)
    } else {
        let safe_h = (avail - CLUSTER_VERTICAL_MARGIN)
            .max(TICK_PITCH_DEFAULT)
            .min(avail);
        (
            TICK_PITCH_DEFAULT,
            ((safe_h / TICK_PITCH_DEFAULT).floor() as usize).max(1),
        )
    };
    let max_visible = max_by_height.min(MAX_VISIBLE_TICKS).max(1);
    let visible_count = total_anchors.min(max_visible);

    let start = if total_anchors <= visible_count {
        0
    } else {
        let center = focus_index
            .unwrap_or_else(|| total_anchors.saturating_sub(1))
            .min(total_anchors - 1);
        let half = visible_count / 2;
        center
            .saturating_sub(half)
            .min(total_anchors - visible_count)
    };
    let end = start + visible_count;

    let cluster_height = (visible_count as f32 * pitch).min(avail);
    let cluster_top = ((avail - cluster_height) * 0.5).max(0.0);

    let slots = (start..end)
        .enumerate()
        .map(|(slot_ix, anchor_index)| {
            let row_top = cluster_top + slot_ix as f32 * pitch;
            CompactTickSlot {
                anchor_index,
                row_top,
                row_height: pitch,
                center_y: row_top + pitch * 0.5,
            }
        })
        .collect();

    CompactRailLayout {
        visible_range: start..end,
        cluster_top,
        cluster_height,
        has_more_above: start > 0,
        has_more_below: end < total_anchors,
        slots,
    }
}

/// Pure declarative target geometry and color emphasis for one tick under the Dock-style fisheye
/// wave curve (`WO-060`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct WaveTickMetrics {
    pub width: f32,
    pub thickness: f32,
    /// Accent blend ratio (`0.0` = neutral muted gray, `1.0` = full brand/semantic accent).
    pub accent_mix: f32,
    pub opacity: f32,
}

/// Computes target bar width, thickness, accent blend ratio, and opacity purely from
/// `(index, hovered_index, state)` with zero timers or mutable state.
pub(crate) fn compute_wave_tick_metrics(
    index: usize,
    hovered_index: Option<usize>,
    state: PromptAnchorTickState,
) -> WaveTickMetrics {
    let is_active = state == PromptAnchorTickState::Active;
    let is_loading = state == PromptAnchorTickState::LoadingTarget;
    let is_unloaded = state == PromptAnchorTickState::Unloaded;

    if let Some(hovered) = hovered_index {
        match index.abs_diff(hovered) {
            0 => WaveTickMetrics {
                width: TICK_WIDTH_WAVE_0,
                thickness: TICK_THICKNESS_EMPHASIS,
                accent_mix: 1.0,
                opacity: 0.98,
            },
            1 => WaveTickMetrics {
                width: TICK_WIDTH_WAVE_1,
                thickness: if is_active || is_loading {
                    TICK_THICKNESS_EMPHASIS
                } else {
                    TICK_THICKNESS_REST
                },
                accent_mix: if is_loading { 0.85 } else { 0.55 },
                opacity: 0.82,
            },
            2 => WaveTickMetrics {
                width: TICK_WIDTH_WAVE_2,
                thickness: if is_active || is_loading {
                    TICK_THICKNESS_EMPHASIS
                } else {
                    TICK_THICKNESS_REST
                },
                accent_mix: if is_loading { 0.85 } else { 0.30 },
                opacity: 0.66,
            },
            _ => {
                if is_loading {
                    WaveTickMetrics {
                        width: TICK_WIDTH_ACTIVE_REST,
                        thickness: TICK_THICKNESS_EMPHASIS,
                        accent_mix: 1.0,
                        opacity: 0.88,
                    }
                } else if is_active {
                    WaveTickMetrics {
                        width: TICK_WIDTH_ACTIVE_REST,
                        thickness: TICK_THICKNESS_EMPHASIS,
                        accent_mix: 1.0,
                        opacity: 0.84,
                    }
                } else {
                    WaveTickMetrics {
                        width: TICK_WIDTH_REST,
                        thickness: TICK_THICKNESS_REST,
                        accent_mix: 0.0,
                        opacity: if is_unloaded { 0.30 } else { 0.44 },
                    }
                }
            }
        }
    } else if is_loading {
        WaveTickMetrics {
            width: TICK_WIDTH_ACTIVE_REST,
            thickness: TICK_THICKNESS_EMPHASIS,
            accent_mix: 1.0,
            opacity: 0.90,
        }
    } else if is_active {
        WaveTickMetrics {
            width: TICK_WIDTH_ACTIVE_REST,
            thickness: TICK_THICKNESS_EMPHASIS,
            accent_mix: 1.0,
            opacity: 0.88,
        }
    } else {
        WaveTickMetrics {
            width: TICK_WIDTH_REST,
            thickness: TICK_THICKNESS_REST,
            accent_mix: 0.0,
            opacity: if is_unloaded { 0.32 } else { 0.48 },
        }
    }
}

/// Linearly interpolates RGB from `base` toward `accent` by `accent_ratio` and applies
/// `target_alpha`, returning the resulting [`Hsla`].
pub(crate) fn mix_hsla(base: Hsla, accent: Hsla, accent_ratio: f32, target_alpha: f32) -> Hsla {
    let t = accent_ratio.clamp(0.0, 1.0);
    let b = Rgba::from(base);
    let a = Rgba::from(accent);
    Hsla::from(Rgba {
        r: b.r + (a.r - b.r) * t,
        g: b.g + (a.g - b.g) * t,
        b: b.b + (a.b - b.b) * t,
        a: target_alpha.clamp(0.0, 1.0),
    })
}

fn wave_tick_color(
    metrics: WaveTickMetrics,
    state: PromptAnchorTickState,
    theme: &GpuiTheme,
) -> Hsla {
    let accent = if state == PromptAnchorTickState::LoadingTarget {
        theme.signal_running
    } else {
        theme.brand
    };
    mix_hsla(theme.text_faint, accent, metrics.accent_mix, metrics.opacity)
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
    hovered: Option<usize>,
    hovered_tick: Option<usize>,
    hovered_preview: bool,
    /// Optional window center override pinned while hovering or scrolling an overflow (>36) rail.
    window_focus: Option<usize>,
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
                hovered: None,
                hovered_tick: None,
                hovered_preview: false,
                window_focus: None,
            })
        },
    );
    let view = slot.read(cx).clone();
    let height = (props.transcript_viewport_height - 24.).max(HIT);
    view.update(cx, |rail, _| {
        if rail.anchors != props.anchors {
            rail.anchors = props.anchors.to_vec();
            rail.hovered = None;
            rail.hovered_tick = None;
            rail.hovered_preview = false;
            rail.window_focus = None;
        }
        let index =
            |id: Option<&str>| id.and_then(|id| props.anchors.iter().position(|a| a.item_id == id));
        let next_active = index(props.active_anchor_id);
        if rail.active != next_active {
            rail.active = next_active;
            if rail.hovered.is_none() {
                rail.window_focus = None;
            }
        }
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
    fn clear_hover(&mut self, cx: &mut Context<Self>) {
        let changed = self.hovered.is_some()
            || self.hovered_tick.is_some()
            || self.hovered_preview
            || self.window_focus.is_some();
        self.hovered = None;
        self.hovered_tick = None;
        self.hovered_preview = false;
        self.window_focus = None;
        if changed {
            cx.notify();
        }
    }

    fn hover_tick(&mut self, anchor_index: usize, over: bool, cx: &mut Context<Self>) {
        if over {
            if self.hovered.is_none() && self.window_focus.is_none() {
                self.window_focus = self
                    .active
                    .or_else(|| Some(self.anchors.len().saturating_sub(1)));
            }
            let changed =
                self.hovered_tick != Some(anchor_index) || self.hovered != Some(anchor_index);
            self.hovered_tick = Some(anchor_index);
            self.hovered = Some(anchor_index);
            if changed {
                cx.notify();
            }
        } else if self.hovered_tick == Some(anchor_index) {
            self.hovered_tick = None;
            if !self.hovered_preview {
                self.hovered = None;
                self.window_focus = None;
            }
            cx.notify();
        }
    }

    fn hover_preview(&mut self, anchor_index: usize, over: bool, cx: &mut Context<Self>) {
        if over {
            let changed = !self.hovered_preview || self.hovered != Some(anchor_index);
            self.hovered_preview = true;
            self.hovered = Some(anchor_index);
            if changed {
                cx.notify();
            }
        } else if self.hovered_preview {
            self.hovered_preview = false;
            if self.hovered_tick.is_none() {
                self.hovered = None;
                self.window_focus = None;
            }
            cx.notify();
        }
    }

    fn shift_window(&mut self, delta: isize, cx: &mut Context<Self>) {
        let total = self.anchors.len();
        if total == 0 {
            return;
        }
        let current = self
            .window_focus
            .or(self.active)
            .unwrap_or_else(|| total.saturating_sub(1));
        let next = (current as isize + delta).clamp(0, (total - 1) as isize) as usize;
        if self.window_focus != Some(next) {
            self.window_focus = Some(next);
            cx.notify();
        }
    }

    fn jump(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(anchor) = self.anchors.get(index).cloned() else {
            return;
        };
        self.clear_hover(cx);
        let _ = self
            .shell
            .update(cx, |shell, cx| shell.jump_to_prompt_anchor(anchor, cx));
    }
}

impl Render for PromptRailView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.global::<GpuiTheme>().clone();
        let focus_index = self.window_focus.or(self.active);
        let layout = compute_compact_rail_layout(self.anchors.len(), self.height, focus_index);
        self.focus
            .resize_with(layout.slots.len(), || cx.focus_handle().tab_stop(true));

        let focused_anchor = if self.hovered.is_none() && window.last_input_was_keyboard() {
            layout.slots.iter().enumerate().find_map(|(slot_ix, slot)| {
                self.focus
                    .get(slot_ix)
                    .is_some_and(|fh| fh.is_focused(window))
                    .then_some(slot.anchor_index)
            })
        } else {
            None
        };
        let effective_hovered = self.hovered.or(focused_anchor);
        let active_id = self.active.and_then(|i| self.anchors.get(i)).map(|a| a.item_id.as_str());
        let loading_id = self.loading.and_then(|i| self.anchors.get(i)).map(|a| a.item_id.as_str());
        let is_overflowing = layout.visible_range.len() < self.anchors.len();
        let row_hit_width = if effective_hovered.is_some() {
            WAVE_HIT_WIDTH
        } else {
            HIT
        };
        let spring_policy = WAVE_SPRING.with_travel(!theme.reduce_motion);

        let mut rail = div()
            .id("prompt-anchor-rail")
            .relative()
            .size_full()
            .on_key_down(cx.listener(|rail, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    rail.clear_hover(cx);
                    window.blur(cx);
                    cx.stop_propagation();
                }
            }))
            .on_scroll(cx.listener(move |rail, event: &ScrollEvent, _, cx| {
                if !is_overflowing {
                    return;
                }
                let delta_y: f32 = event.delta.pixel_delta(px(20.)).y.into();
                if delta_y.abs() > 0.5 {
                    let step = if delta_y > 0.0 {
                        -OVERFLOW_WHEEL_STEP
                    } else {
                        OVERFLOW_WHEEL_STEP
                    };
                    rail.shift_window(step, cx);
                    cx.stop_propagation();
                }
            }));

        if layout.has_more_above {
            let cue_top = (layout.cluster_top - 12.).max(0.);
            rail = rail.child(
                div()
                    .id("prompt-anchor-more-above")
                    .absolute()
                    .right_0()
                    .top(px(cue_top))
                    .w(px(HIT))
                    .h(px(10.))
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap(px(2.))
                    .on_click(cx.listener(|rail, _, _, cx| {
                        cx.stop_propagation();
                        rail.shift_window(-OVERFLOW_CLICK_STEP, cx);
                    }))
                    .child(div().size(px(2.)).rounded_full().bg(theme.text_faint.alpha(0.55)))
                    .child(div().size(px(2.)).rounded_full().bg(theme.text_faint.alpha(0.55)))
                    .child(div().size(px(2.)).rounded_full().bg(theme.text_faint.alpha(0.55))),
            );
        }

        let mut preview_slot: Option<&CompactTickSlot> = None;
        for (slot_ix, slot) in layout.slots.iter().enumerate() {
            let anchor_ix = slot.anchor_index;
            let anchor = &self.anchors[anchor_ix];
            let state = resolve_prompt_anchor_tick_state(
                anchor,
                anchor_ix >= self.first_loaded,
                active_id,
                loading_id,
            );
            let metrics = compute_wave_tick_metrics(anchor_ix, effective_hovered, state);
            let bar_width = gpui_base::motion::spring(
                (anchor_ix, "prompt-rail-w"),
                metrics.width,
                spring_policy,
                window,
                cx,
            );
            let bar_color = wave_tick_color(metrics, state, &theme);
            let has_pending = self.pending == Some(anchor_ix);

            if effective_hovered == Some(anchor_ix) {
                preview_slot = Some(slot);
            }

            rail = rail.child(
                div()
                    .id(("prompt-anchor-tick", anchor_ix))
                    .track_focus(&self.focus[slot_ix])
                    .absolute()
                    .right_0()
                    .top(px(slot.row_top))
                    .w(px(row_hit_width))
                    .h(px(slot.row_height))
                    .cursor_pointer()
                    .focus_visible(|s| s.bg(theme.active.opacity(0.35)).rounded(px(4.)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap(px(4.))
                    .on_hover(cx.listener(move |rail, over: &bool, _, cx| {
                        rail.hover_tick(anchor_ix, *over, cx);
                    }))
                    .on_click(cx.listener(move |rail, _, _, cx| {
                        cx.stop_propagation();
                        rail.jump(anchor_ix, cx);
                    }))
                    .on_key_down(cx.listener(move |rail, event: &gpui::KeyDownEvent, _, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            cx.stop_propagation();
                            rail.jump(anchor_ix, cx);
                        }
                    }))
                    .when(has_pending, |el| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .size(px(4.))
                                .rounded_full()
                                .bg(theme.caution),
                        )
                    })
                    .child(
                        div()
                            .flex_shrink_0()
                            .w(px(bar_width))
                            .h(px(metrics.thickness))
                            .rounded_full()
                            .bg(bar_color),
                    ),
            );
        }

        if layout.has_more_below {
            let cue_top = (layout.cluster_top + layout.cluster_height + 2.)
                .min((self.height - 10.).max(0.));
            rail = rail.child(
                div()
                    .id("prompt-anchor-more-below")
                    .absolute()
                    .right_0()
                    .top(px(cue_top))
                    .w(px(HIT))
                    .h(px(10.))
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap(px(2.))
                    .on_click(cx.listener(|rail, _, _, cx| {
                        cx.stop_propagation();
                        rail.shift_window(OVERFLOW_CLICK_STEP, cx);
                    }))
                    .child(div().size(px(2.)).rounded_full().bg(theme.text_faint.alpha(0.55)))
                    .child(div().size(px(2.)).rounded_full().bg(theme.text_faint.alpha(0.55)))
                    .child(div().size(px(2.)).rounded_full().bg(theme.text_faint.alpha(0.55))),
            );
        }

        if let Some(slot) = preview_slot {
            let anchor_ix = slot.anchor_index;
            let anchor = &self.anchors[anchor_ix];
            let state = resolve_prompt_anchor_tick_state(
                anchor,
                anchor_ix >= self.first_loaded,
                active_id,
                loading_id,
            );
            let card_h = PROMPT_RAIL_PREVIEW_ESTIMATED_HEIGHT.min(self.height);
            let top = clamp_preview_card_top(
                slot.center_y + 12.,
                card_h,
                self.height + 24.,
                PROMPT_RAIL_PREVIEW_MARGIN,
            ) - 12.;
            let badge_color = match state {
                PromptAnchorTickState::LoadingTarget => theme.signal_running_ink,
                PromptAnchorTickState::Active => theme.brand,
                PromptAnchorTickState::Unloaded => theme.caution,
                PromptAnchorTickState::Loaded => theme.text_faint,
            };
            let preview_text = if anchor.prompt_preview.trim().is_empty() {
                "（无文本提问）".to_string()
            } else {
                anchor.prompt_preview.clone()
            };

            let card = div()
                .id(("prompt-anchor-preview", anchor_ix))
                .absolute()
                .right(px(WAVE_HIT_WIDTH))
                .top(px(top))
                .pr(px(PREVIEW_BRIDGE_GAP))
                .on_hover(cx.listener(move |rail, over: &bool, _, cx| {
                    rail.hover_preview(anchor_ix, *over, cx);
                }))
                .child(
                    div()
                        .id(("prompt-choose", anchor_ix))
                        .w(px(PROMPT_RAIL_PREVIEW_WIDTH))
                        .max_h(px(self.height.min(116.)))
                        .px(px(12.))
                        .py(px(10.))
                        .rounded(px(10.))
                        .bg(theme.floating)
                        .border_1()
                        .border_color(theme.line_strong)
                        .shadow(theme.sh_floating.clone())
                        .cursor_pointer()
                        .hover(|s| s.border_color(theme.brand.opacity(0.45)))
                        .flex()
                        .flex_col()
                        .gap(px(5.))
                        .on_click(cx.listener(move |rail, _, _, cx| {
                            cx.stop_propagation();
                            rail.jump(anchor_ix, cx);
                        }))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(8.))
                                .text_size(px(theme.typo.caption_size))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.))
                                        .font_features(theme.tabular_nums())
                                        .child(
                                            div()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(theme.brand)
                                                .child(format!("#{}", anchor.turn_index)),
                                        )
                                        .child(
                                            div()
                                                .text_color(theme.text_muted)
                                                .child(anchor.timestamp.clone()),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_color(badge_color)
                                        .child(state.badge_label()),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .text_color(theme.text)
                                .line_height(px(20.))
                                .max_h(px(40.))
                                .overflow_hidden()
                                .child(preview_text),
                        ),
                );
            rail = rail.child(card);
        }

        rail
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::rgb;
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
            latest_loaded_seq: None,
            has_older_history,
            has_newer_history: false,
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
    fn wo060_right_edge_geometry_clears_resizer_and_scrollbar() {
        // Wide panes dock at the 10 DIP right-edge inset rather than floating in mid-canvas.
        assert_eq!(rail_right(1600., 720.), RAIL_RIGHT_EDGE);
        assert_eq!(rail_right(1192., 960.), RAIL_RIGHT_EDGE);
        assert_eq!(rail_right(912., 720.), RAIL_RIGHT_EDGE);
        // Tight gutters compress smoothly down to 4 DIP to clear both scrollbar and resizer.
        assert_eq!(rail_right(784., 720.), RAIL_RIGHT_MIN);
        assert_eq!(rail_right(1192., 1128.), RAIL_RIGHT_MIN);
        assert_eq!(rail_right(540., 720.), RAIL_RIGHT_MIN);

        for main_w in [784., 960., 1192., 1600.] {
            let max_content = main_w - 64.;
            let right_offset = rail_right(main_w, max_content);
            assert!(right_offset >= RAIL_RIGHT_MIN);
            assert!(right_offset <= RAIL_RIGHT_EDGE);
            assert!(right_offset + HIT <= (main_w - max_content) / 2. - 4.);
        }
    }

    #[test]
    fn wo060_compact_clustered_layout_centers_vertically_with_fixed_pitch() {
        let layout = compute_compact_rail_layout(10, 600.0, Some(4));
        assert_eq!(layout.visible_range, 0..10);
        assert!(!layout.has_more_above);
        assert!(!layout.has_more_below);
        assert_eq!(layout.slots[0].row_height, TICK_PITCH_DEFAULT);
        assert_eq!(layout.cluster_height, 10.0 * TICK_PITCH_DEFAULT);
        assert!((layout.cluster_top - (600.0 - 110.0) * 0.5).abs() < 1e-4);
        assert_eq!(layout.slots.len(), 10);
        // Adjacent ticks maintain exact fixed compact center-to-center spacing (11px).
        assert!(
            layout
                .slots
                .windows(2)
                .all(|w| (w[1].center_y - w[0].center_y - TICK_PITCH_DEFAULT).abs() < 1e-4)
        );
        // Cluster stays compactly centered rather than stretched to full viewport edges.
        assert!(layout.slots.first().unwrap().row_top > 150.0);
        assert!(layout.slots.last().unwrap().row_top + TICK_PITCH_DEFAULT < 450.0);

        // Single anchor is centered cleanly in the viewport.
        let single = compute_compact_rail_layout(1, 500.0, Some(0));
        assert_eq!(single.slots.len(), 1);
        assert!((single.slots[0].center_y - 250.0).abs() < 1e-4);
    }

    #[test]
    fn wo060_fisheye_wave_width_and_accent_curve_strictly_monotonic() {
        // Resting state: normal ticks stay compact 10px, active tick extends to 14px with brand.
        let rest_loaded = compute_wave_tick_metrics(2, None, PromptAnchorTickState::Loaded);
        let rest_active = compute_wave_tick_metrics(3, None, PromptAnchorTickState::Active);
        let rest_unloaded = compute_wave_tick_metrics(0, None, PromptAnchorTickState::Unloaded);
        assert_eq!(rest_loaded.width, TICK_WIDTH_REST);
        assert_eq!(rest_loaded.accent_mix, 0.0);
        assert_eq!(rest_active.width, TICK_WIDTH_ACTIVE_REST);
        assert_eq!(rest_active.accent_mix, 1.0);
        assert!(rest_unloaded.opacity < rest_loaded.opacity);

        // Hover wave centered at index 5: d=0 > d=1 > d=2 > d>=3 on both sides.
        let d0 = compute_wave_tick_metrics(5, Some(5), PromptAnchorTickState::Loaded);
        let d1_up = compute_wave_tick_metrics(4, Some(5), PromptAnchorTickState::Loaded);
        let d1_down = compute_wave_tick_metrics(6, Some(5), PromptAnchorTickState::Loaded);
        let d2_up = compute_wave_tick_metrics(3, Some(5), PromptAnchorTickState::Loaded);
        let d2_down = compute_wave_tick_metrics(7, Some(5), PromptAnchorTickState::Loaded);
        let d3 = compute_wave_tick_metrics(8, Some(5), PromptAnchorTickState::Loaded);

        assert_eq!(d1_up, d1_down);
        assert_eq!(d2_up, d2_down);
        assert!(d0.width >= 28.0 && d0.width <= 30.0);
        assert!(d1_up.width >= 20.0 && d1_up.width <= 22.0);
        assert!(d2_up.width >= 14.0 && d2_up.width <= 16.0);
        assert_eq!(d3.width, 10.0);
        assert!(d0.width > d1_up.width);
        assert!(d1_up.width > d2_up.width);
        assert!(d2_up.width > d3.width);
        assert!(d0.accent_mix > d1_up.accent_mix);
        assert!(d1_up.accent_mix > d2_up.accent_mix);
        assert!(d2_up.accent_mix > d3.accent_mix);
        assert_eq!(d3.accent_mix, 0.0);

        // Active tick outside the wave radius (d >= 3) still preserves its 14px location cue.
        let far_active = compute_wave_tick_metrics(0, Some(5), PromptAnchorTickState::Active);
        assert_eq!(far_active.width, TICK_WIDTH_ACTIVE_REST);
        assert_eq!(far_active.accent_mix, 1.0);
    }

    #[test]
    fn wo060_overflow_window_slices_safely_for_large_anchor_counts_and_short_viewports() {
        // 100 anchors on a 600 DIP viewport cap at MAX_VISIBLE_TICKS (36) centered on focus.
        let mid = compute_compact_rail_layout(100, 600.0, Some(50));
        assert_eq!(mid.visible_range.len(), MAX_VISIBLE_TICKS);
        assert!(mid.visible_range.contains(&50));
        assert!(mid.has_more_above);
        assert!(mid.has_more_below);
        assert!(mid.cluster_top >= 0.0);
        assert!(mid.cluster_top + mid.cluster_height <= 600.0 + 1e-4);

        // Focus at head clamps start to 0; focus at tail clamps end to total.
        let head = compute_compact_rail_layout(100, 600.0, Some(0));
        assert_eq!(head.visible_range, 0..MAX_VISIBLE_TICKS);
        assert!(!head.has_more_above);
        assert!(head.has_more_below);

        let tail = compute_compact_rail_layout(100, 600.0, Some(99));
        assert_eq!(tail.visible_range, (100 - MAX_VISIBLE_TICKS)..100);
        assert!(tail.has_more_above);
        assert!(!tail.has_more_below);

        // Short viewport further bounds visible count so ticks never overflow top or bottom.
        let short = compute_compact_rail_layout(100, 180.0, Some(40));
        assert!(short.visible_range.len() < MAX_VISIBLE_TICKS);
        assert!(short.visible_range.contains(&40));
        assert!(short.cluster_top >= 0.0);
        assert!(short.cluster_top + short.cluster_height <= 180.0 + 1e-4);

        // Degenerate zero/tiny heights never panic or overflow.
        let tiny = compute_compact_rail_layout(10, 6.0, Some(3));
        assert_eq!(tiny.slots.len(), 1);
        assert!(tiny.cluster_top + tiny.cluster_height <= 6.0 + 1e-4);
        assert!(compute_compact_rail_layout(0, 500.0, None).slots.is_empty());
    }

    #[test]
    fn wo060_mix_hsla_interpolates_endpoints_and_preserves_target_alpha() {
        let gray = Hsla::from(rgb(0x808080));
        let brand = Hsla::from(rgb(0xf2bb7c));

        let c0 = Rgba::from(mix_hsla(gray, brand, 0.0, 0.48));
        let c55 = Rgba::from(mix_hsla(gray, brand, 0.55, 0.82));
        let c100 = Rgba::from(mix_hsla(gray, brand, 1.0, 0.98));

        assert!((c0.a - 0.48).abs() < 1e-4);
        assert!((c55.a - 0.82).abs() < 1e-4);
        assert!((c100.a - 0.98).abs() < 1e-4);
        // Red channel increases monotonically from gray (0x80) toward warm amber (0xf2).
        assert!(c0.r < c55.r && c55.r < c100.r);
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
