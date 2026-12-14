//! Pure three-column paper layout geometry and adaptive resize state.
//!
//! All dimensions are in device-independent pixels (DIP) locked to
//! `TECH_BASELINES.md §2.1`:
//! - Outer margin and inter-sheet gap: 8 DIP
//! - Left sidebar: 288 DIP on wide viewports (`>= 1024 DIP`), 256 DIP when narrower, collapsible
//! - Center thread sheet: minimum protected width 360 DIP
//! - Right panel: default 420 DIP, draggable down to 360 DIP (tight floor 300 DIP),
//!   capped at 70% of viewport width; zero width jitter across tab switches
//! - Narrow window (`< 1200 DIP`, e.g. `1100x720`): right panel prioritizes auto-collapse
//!   and can be reopened via the thread header toggle

/// Outer window margin and gap between adjacent paper sheets (DIP).
pub const OUTER_GAP: f32 = 8.0;
/// Left sidebar width when viewport width >= `SIDEBAR_WIDE_BREAKPOINT` (DIP).
pub const SIDEBAR_WIDE_WIDTH: f32 = 288.0;
/// Left sidebar width when viewport width < `SIDEBAR_WIDE_BREAKPOINT` (DIP).
pub const SIDEBAR_COMPACT_WIDTH: f32 = 256.0;
/// Viewport width threshold switching left sidebar between 256 DIP and 288 DIP.
pub const SIDEBAR_WIDE_BREAKPOINT: f32 = 1024.0;

/// Minimum protected width for the center conversation sheet (DIP).
pub const MAIN_MIN_WIDTH: f32 = 360.0;
/// Default right panel width (DIP).
pub const RIGHT_PANEL_DEFAULT_WIDTH: f32 = 420.0;
/// User drag minimum for the right panel when space permits (DIP).
pub const RIGHT_PANEL_MIN_WIDTH: f32 = 360.0;
/// Hard floor when the viewport is too narrow to fit both `MAIN_MIN_WIDTH` and `RIGHT_PANEL_MIN_WIDTH`.
pub const RIGHT_PANEL_FLOOR_WIDTH: f32 = 300.0;
/// Maximum right panel width as a fraction of total viewport width.
pub const RIGHT_PANEL_MAX_VIEWPORT_RATIO: f32 = 0.70;
/// Viewport width below which the right panel auto-collapses to protect the thread sheet.
pub const RIGHT_PANEL_AUTO_OPEN_MIN_VIEWPORT: f32 = 1200.0;

/// Thread header and right panel tab header height (DIP).
pub const THREAD_HEADER_HEIGHT: f32 = 48.0;
/// Windows caption control ghost button size (DIP).
pub const WINDOW_CONTROL_SIZE: f32 = 32.0;

/// Active tab inside the right panel paper sheet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RightPanelTab {
    #[default]
    Info,
    Changes,
}

impl RightPanelTab {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Info => "信息",
            Self::Changes => "改动",
        }
    }

    pub const fn index(self) -> usize {
        match self {
            Self::Info => 0,
            Self::Changes => 1,
        }
    }

    pub fn from_cli_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "info" => Some(Self::Info),
            "changes" => Some(Self::Changes),
            _ => None,
        }
    }
}

/// Active bottom capsule navigation item in the left sidebar (unified with `model::SidebarNavTab`).
pub use crate::model::SidebarNavTab as SidebarNavSection;

/// Window frame chrome strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WindowChromeMode {
    /// Custom Oryn borderless chrome with Windows `WindowControlArea` hit testing.
    #[default]
    Custom,
    /// Native OS system titlebar fallback while preserving the three-sheet interior layout.
    Native,
}

/// Where the Windows minimize / maximize-restore / close controls are rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowControlsSlot {
    /// Right end of the right panel tab bar (replaces the redundant panel `×` button).
    RightPanelHeader,
    /// Right end of the center thread header when the right panel is collapsed.
    ThreadHeader,
    /// Rendered by Windows OS native titlebar (`--native-titlebar` fallback).
    SystemTitlebar,
}

/// Pure input parameters for computing the three-column layout metrics.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutInput {
    pub viewport_width: f32,
    pub viewport_height: f32,
    pub sidebar_open: bool,
    /// `None` follows automatic narrow-window collapse; `Some(v)` is an explicit user toggle.
    pub right_panel_override: Option<bool>,
    pub right_panel_desired_width: f32,
    pub right_panel_tab: RightPanelTab,
    pub chrome_mode: WindowChromeMode,
}

/// Pure computed dimensions and chrome placement for one render frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutMetrics {
    pub outer_gap: f32,
    pub sidebar_visible: bool,
    pub sidebar_width: f32,
    pub main_width: f32,
    pub right_panel_visible: bool,
    pub right_panel_auto_collapsed: bool,
    pub right_panel_width: f32,
    pub right_panel_resizable: bool,
    pub controls_slot: WindowControlsSlot,
    pub show_right_panel_close_x: bool,
}

/// Computes the maximum usable right-panel width for the current viewport and sidebar state,
/// matching `compute_layout`'s effective cap (`min(70% viewport, remaining space after MAIN_MIN_WIDTH)`).
pub fn max_right_panel_width(viewport_width: f32, sidebar_open: bool) -> f32 {
    let vw = if viewport_width.is_finite() && viewport_width > 0.0 {
        viewport_width
    } else {
        1280.0
    };
    let sidebar_width = if !sidebar_open {
        0.0
    } else if vw >= SIDEBAR_WIDE_BREAKPOINT {
        SIDEBAR_WIDE_WIDTH
    } else {
        SIDEBAR_COMPACT_WIDTH
    };
    let inner_width = (vw - OUTER_GAP * 2.0).max(0.0);
    let left_footprint = if sidebar_open {
        sidebar_width + OUTER_GAP
    } else {
        0.0
    };
    let thread_and_right_space = (inner_width - left_footprint).max(0.0);
    let cap_70 = RIGHT_PANEL_MIN_WIDTH.max((vw * RIGHT_PANEL_MAX_VIEWPORT_RATIO).floor());
    let max_with_main_protected = (thread_and_right_space - MAIN_MIN_WIDTH - OUTER_GAP)
        .max(RIGHT_PANEL_FLOOR_WIDTH);
    cap_70.min(max_with_main_protected).round()
}

/// Clamps the user-desired right panel width to `[360, max(360, floor(viewport * 0.70))]`.
pub fn clamp_right_panel_desired_width(width: f32, viewport_width: f32) -> f32 {
    let safe_viewport = if viewport_width.is_finite() && viewport_width > 0.0 {
        viewport_width
    } else {
        1280.0
    };
    let max_width = RIGHT_PANEL_MIN_WIDTH.max((safe_viewport * RIGHT_PANEL_MAX_VIEWPORT_RATIO).floor());
    let candidate = if width.is_finite() {
        width
    } else {
        RIGHT_PANEL_DEFAULT_WIDTH
    };
    candidate.clamp(RIGHT_PANEL_MIN_WIDTH, max_width).round()
}

/// Determines which bar hosts the Windows caption controls.
pub const fn window_controls_slot(
    chrome_mode: WindowChromeMode,
    right_panel_visible: bool,
) -> WindowControlsSlot {
    match chrome_mode {
        WindowChromeMode::Native => WindowControlsSlot::SystemTitlebar,
        WindowChromeMode::Custom if right_panel_visible => WindowControlsSlot::RightPanelHeader,
        WindowChromeMode::Custom => WindowControlsSlot::ThreadHeader,
    }
}

/// Computes the exact three-column paper layout metrics for the given viewport and state.
///
/// The computed `right_panel_width` intentionally ignores `input.right_panel_tab` so switching
/// between "信息" and "改动" causes zero width jitter.
pub fn compute_layout(input: &LayoutInput) -> LayoutMetrics {
    let _ = input.right_panel_tab;
    let vw = if input.viewport_width.is_finite() && input.viewport_width > 0.0 {
        input.viewport_width
    } else {
        1280.0
    };

    let sidebar_visible = input.sidebar_open;
    let sidebar_width = if !sidebar_visible {
        0.0
    } else if vw >= SIDEBAR_WIDE_BREAKPOINT {
        SIDEBAR_WIDE_WIDTH
    } else {
        SIDEBAR_COMPACT_WIDTH
    };

    let auto_open = vw >= RIGHT_PANEL_AUTO_OPEN_MIN_VIEWPORT;
    let right_panel_visible = input.right_panel_override.unwrap_or(auto_open);
    let right_panel_auto_collapsed = !right_panel_visible && !auto_open && input.right_panel_override.is_none();

    let inner_width = (vw - OUTER_GAP * 2.0).max(0.0);
    let left_footprint = if sidebar_visible {
        sidebar_width + OUTER_GAP
    } else {
        0.0
    };
    let thread_and_right_space = (inner_width - left_footprint).max(0.0);

    let (right_panel_width, right_panel_resizable) = if !right_panel_visible {
        (0.0, false)
    } else {
        let clamped_desired = clamp_right_panel_desired_width(input.right_panel_desired_width, vw);
        let max_avail = max_right_panel_width(vw, sidebar_visible);
        let effective = clamped_desired.min(max_avail).round();
        let resizable = thread_and_right_space >= MAIN_MIN_WIDTH + OUTER_GAP + RIGHT_PANEL_MIN_WIDTH;
        (effective, resizable)
    };

    let right_footprint = if right_panel_visible {
        right_panel_width + OUTER_GAP
    } else {
        0.0
    };
    let main_width = (thread_and_right_space - right_footprint).max(0.0);

    let controls_slot = window_controls_slot(input.chrome_mode, right_panel_visible);
    let show_right_panel_close_x =
        right_panel_visible && controls_slot != WindowControlsSlot::RightPanelHeader;

    LayoutMetrics {
        outer_gap: OUTER_GAP,
        sidebar_visible,
        sidebar_width,
        main_width,
        right_panel_visible,
        right_panel_auto_collapsed,
        right_panel_width,
        right_panel_resizable,
        controls_slot,
        show_right_panel_close_x,
    }
}

/// Stateful controller wrapping `compute_layout` for live resize and user toggles.
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutState {
    pub sidebar_open: bool,
    pub right_panel_override: Option<bool>,
    pub right_panel_desired_width: f32,
    pub right_panel_tab: RightPanelTab,
    pub sidebar_nav: SidebarNavSection,
    pub chrome_mode: WindowChromeMode,
    last_viewport_width: Option<f32>,
}

impl LayoutState {
    pub fn new(chrome_mode: WindowChromeMode) -> Self {
        Self {
            sidebar_open: true,
            right_panel_override: None,
            right_panel_desired_width: RIGHT_PANEL_DEFAULT_WIDTH,
            right_panel_tab: RightPanelTab::Info,
            sidebar_nav: SidebarNavSection::Threads,
            chrome_mode,
            last_viewport_width: None,
        }
    }

    /// Updates responsive state when the window width changes across the narrow-window threshold.
    pub fn sync_viewport_width(&mut self, viewport_width: f32) {
        if let Some(prev) = self.last_viewport_width {
            let was_wide = prev >= RIGHT_PANEL_AUTO_OPEN_MIN_VIEWPORT;
            let is_wide = viewport_width >= RIGHT_PANEL_AUTO_OPEN_MIN_VIEWPORT;
            // Crossing from wide into narrow automatically collapses the right panel first.
            if was_wide && !is_wide {
                self.right_panel_override = None;
            }
        }
        self.last_viewport_width = Some(viewport_width);
    }

    pub fn toggle_sidebar(&mut self) {
        self.sidebar_open = !self.sidebar_open;
    }

    pub fn toggle_right_panel(&mut self, viewport_width: f32) {
        let currently_open = self
            .right_panel_override
            .unwrap_or(viewport_width >= RIGHT_PANEL_AUTO_OPEN_MIN_VIEWPORT);
        self.right_panel_override = Some(!currently_open);
    }

    pub fn close_right_panel(&mut self) {
        self.right_panel_override = Some(false);
    }

    pub fn set_right_panel_width(&mut self, width: f32, viewport_width: f32) {
        self.right_panel_desired_width = clamp_right_panel_desired_width(width, viewport_width);
    }

    /// Updates right-panel width during live drag, clamping to the effective maximum available
    /// width from `compute_layout` so dragging past the left bound never creates a retreat dead zone.
    pub fn drag_right_panel_width(&mut self, width: f32, viewport_width: f32) {
        let max_avail = max_right_panel_width(viewport_width, self.sidebar_open);
        let min_avail = RIGHT_PANEL_MIN_WIDTH.min(max_avail);
        let candidate = if width.is_finite() {
            width
        } else {
            RIGHT_PANEL_DEFAULT_WIDTH
        };
        self.right_panel_desired_width = candidate.clamp(min_avail, max_avail).round();
    }

    pub fn set_right_panel_tab(&mut self, tab: RightPanelTab) {
        self.right_panel_tab = tab;
    }

    pub fn set_sidebar_nav(&mut self, nav: SidebarNavSection) {
        self.sidebar_nav = nav;
    }

    pub fn metrics(&self, viewport_width: f32, viewport_height: f32) -> LayoutMetrics {
        compute_layout(&LayoutInput {
            viewport_width,
            viewport_height,
            sidebar_open: self.sidebar_open,
            right_panel_override: self.right_panel_override,
            right_panel_desired_width: self.right_panel_desired_width,
            right_panel_tab: self.right_panel_tab,
            chrome_mode: self.chrome_mode,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_viewport_uses_exact_oryn_three_column_dimensions() {
        let state = LayoutState::new(WindowChromeMode::Custom);
        let m = state.metrics(1440.0, 860.0);

        assert_eq!(m.outer_gap, 8.0);
        assert!(m.sidebar_visible);
        assert_eq!(m.sidebar_width, 288.0);
        assert!(m.right_panel_visible);
        assert!(!m.right_panel_auto_collapsed);
        assert_eq!(m.right_panel_width, 420.0);
        assert_eq!(m.main_width, 1440.0 - 16.0 - 288.0 - 8.0 - 8.0 - 420.0);
        assert_eq!(m.main_width, 700.0);
        assert!(m.right_panel_resizable);
        assert_eq!(m.controls_slot, WindowControlsSlot::RightPanelHeader);
        assert!(!m.show_right_panel_close_x);
    }

    #[test]
    fn sidebar_switches_to_256_below_1024_and_can_collapse() {
        let mut state = LayoutState::new(WindowChromeMode::Custom);
        let narrow = state.metrics(980.0, 720.0);
        assert!(narrow.sidebar_visible);
        assert_eq!(narrow.sidebar_width, 256.0);

        state.toggle_sidebar();
        let collapsed = state.metrics(980.0, 720.0);
        assert!(!collapsed.sidebar_visible);
        assert_eq!(collapsed.sidebar_width, 0.0);
        assert_eq!(collapsed.main_width, 980.0 - 16.0);
    }

    #[test]
    fn narrow_1100x720_auto_collapses_right_panel_and_allows_reopen() {
        let mut state = LayoutState::new(WindowChromeMode::Custom);
        state.sync_viewport_width(1440.0);
        assert!(state.metrics(1440.0, 860.0).right_panel_visible);

        // Shrink window to 1100x720 -> right panel auto-collapses first and controls move to thread header.
        state.sync_viewport_width(1100.0);
        let narrow = state.metrics(1100.0, 720.0);
        assert!(narrow.sidebar_visible);
        assert_eq!(narrow.sidebar_width, 288.0);
        assert!(!narrow.right_panel_visible);
        assert!(narrow.right_panel_auto_collapsed);
        assert_eq!(narrow.right_panel_width, 0.0);
        assert_eq!(narrow.controls_slot, WindowControlsSlot::ThreadHeader);
        assert_eq!(narrow.main_width, 1100.0 - 16.0 - 288.0 - 8.0);

        // User reopens right panel from thread header toggle -> center retains >= 360 DIP.
        state.toggle_right_panel(1100.0);
        let reopened = state.metrics(1100.0, 720.0);
        assert!(reopened.right_panel_visible);
        assert!(!reopened.right_panel_auto_collapsed);
        assert!(reopened.main_width >= MAIN_MIN_WIDTH);
        assert_eq!(reopened.controls_slot, WindowControlsSlot::RightPanelHeader);
    }

    #[test]
    fn right_panel_drag_respects_360_min_and_70_percent_max() {
        let mut state = LayoutState::new(WindowChromeMode::Custom);

        // Dragging below 360 clamps cleanly to 360 DIP.
        state.set_right_panel_width(220.0, 1440.0);
        assert_eq!(state.right_panel_desired_width, 360.0);
        let m_min = state.metrics(1440.0, 860.0);
        assert_eq!(m_min.right_panel_width, 360.0);

        // Dragging very wide clamps to 70% of viewport width (1440 * 0.70 = 1008),
        // while effective width still protects MAIN_MIN_WIDTH (360 DIP).
        state.set_right_panel_width(1300.0, 1440.0);
        assert_eq!(state.right_panel_desired_width, 1008.0);
        let m_max = state.metrics(1440.0, 860.0);
        assert!(m_max.main_width >= MAIN_MIN_WIDTH);
        assert_eq!(m_max.right_panel_width, 1440.0 - 16.0 - 288.0 - 8.0 - 8.0 - 360.0);
    }

    #[test]
    fn switching_right_panel_tabs_produces_zero_width_jitter() {
        let mut state = LayoutState::new(WindowChromeMode::Custom);
        state.set_right_panel_width(412.0, 1440.0);

        state.set_right_panel_tab(RightPanelTab::Info);
        let info_metrics = state.metrics(1440.0, 860.0);

        state.set_right_panel_tab(RightPanelTab::Changes);
        let changes_metrics = state.metrics(1440.0, 860.0);

        assert_eq!(info_metrics.right_panel_width, changes_metrics.right_panel_width);
        assert_eq!(info_metrics.main_width, changes_metrics.main_width);
        assert_eq!(info_metrics.sidebar_width, changes_metrics.sidebar_width);
    }

    #[test]
    fn native_titlebar_fallback_hides_custom_window_controls_and_keeps_panel_x() {
        let state = LayoutState::new(WindowChromeMode::Native);
        let m = state.metrics(1440.0, 860.0);

        assert_eq!(m.controls_slot, WindowControlsSlot::SystemTitlebar);
        assert!(m.show_right_panel_close_x);
        assert_eq!(m.sidebar_width, 288.0);
        assert_eq!(m.right_panel_width, 420.0);
        assert_eq!(m.main_width, 700.0);
    }

    #[test]
    fn drag_right_panel_width_clamps_to_effective_max_without_retreat_dead_zone() {
        let mut state = LayoutState::new(WindowChromeMode::Custom);
        // 1440 viewport with 288 sidebar open: available max right width is 760 DIP
        // (1440 - 16 outer - 288 sidebar - 8 gap - 360 main_min - 8 gap = 760).
        let expected_max = 760.0;
        assert_eq!(max_right_panel_width(1440.0, true), expected_max);

        // Dragging far past the left limit clamps desired width directly to 760 (not 1008).
        state.drag_right_panel_width(1200.0, 1440.0);
        assert_eq!(state.right_panel_desired_width, expected_max);
        assert_eq!(state.metrics(1440.0, 860.0).right_panel_width, expected_max);

        // Pulling right by 10 DIP immediately shrinks without any dead zone.
        state.drag_right_panel_width(expected_max - 10.0, 1440.0);
        assert_eq!(state.right_panel_desired_width, expected_max - 10.0);
        assert_eq!(
            state.metrics(1440.0, 860.0).right_panel_width,
            expected_max - 10.0
        );

        // Collapsing the sidebar raises the available cap up to 70% of viewport (1008 DIP).
        state.toggle_sidebar();
        assert_eq!(max_right_panel_width(1440.0, false), 1008.0);
        state.drag_right_panel_width(1200.0, 1440.0);
        assert_eq!(state.right_panel_desired_width, 1008.0);
    }
}
