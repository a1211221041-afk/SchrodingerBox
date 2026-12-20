//! Pure three-column paper layout geometry and adaptive resize state.
//!
//! All dimensions are in device-independent pixels (DIP) locked to
//! `TECH_BASELINES.md §2.1` and `V4-15`:
//! - Outer margin and inter-sheet gap: 8 DIP
//! - Left sidebar: 288 DIP on wide viewports (`>= 1024 DIP`), 256 DIP when narrower, collapsible
//! - Center thread sheet: minimum protected width 360 DIP
//! - Right panel: default 420 DIP, draggable down to 360 DIP (tight floor 300 DIP),
//!   capped at 70% of viewport width; zero width jitter across tab switches
//! - Empty state (`is_empty_state == true`): defaults to two columns (left + center) with the
//!   blank right panel hidden unless explicitly opened by the user
//! - Medium width (`760 <= vw < 1200`, e.g. `1100x720`): right panel prioritizes auto-collapse;
//!   opening it via the header toggle temporarily collapses the left sidebar to protect the center
//!   sheet, and closing it restores the user's sidebar preference
//! - Ultra-narrow (`< 760 DIP`, e.g. `640x480`): both side panels switch to mutually exclusive
//!   overlay drawers so the center sheet, composer, and window controls remain uncrushed

/// Outer window margin and gap between adjacent paper sheets (DIP).
pub const OUTER_GAP: f32 = 8.0;
/// Left sidebar width when viewport width >= `SIDEBAR_WIDE_BREAKPOINT` (DIP).
pub const SIDEBAR_WIDE_WIDTH: f32 = 288.0;
/// Left sidebar width when viewport width < `SIDEBAR_WIDE_BREAKPOINT` (DIP).
pub const SIDEBAR_COMPACT_WIDTH: f32 = 256.0;
/// Minimum user-resizable left sidebar width when space permits (DIP).
pub const SIDEBAR_MIN_WIDTH: f32 = 220.0;
/// Maximum user-resizable left sidebar width when space permits (DIP).
pub const SIDEBAR_MAX_WIDTH: f32 = 480.0;
/// Viewport width threshold switching left sidebar between 256 DIP and 288 DIP.
pub const SIDEBAR_WIDE_BREAKPOINT: f32 = 1024.0;
/// Viewport width below which sidebars become mutually exclusive overlay drawers (`V4-15`).
/// Matches `OUTER_GAP * 3 + MAIN_MIN_WIDTH + RIGHT_PANEL_MIN_WIDTH` (`744` DIP) rounded up cleanly.
pub const DRAWER_BREAKPOINT: f32 = 760.0;

/// Minimum protected width for the center conversation sheet (DIP).
pub const MAIN_MIN_WIDTH: f32 = 360.0;
/// Default centered conversation reading width (DIP).
pub const MAIN_CONTENT_DEFAULT_WIDTH: f32 = 720.0;
/// Minimum user-resizable conversation reading width when space permits (DIP).
pub const MAIN_CONTENT_MIN_WIDTH: f32 = 480.0;
/// Upper sanity cap for persisted user preference width (DIP).
pub const MAIN_CONTENT_MAX_PREF_WIDTH: f32 = 3840.0;
/// Reserved horizontal gutter on each side of the centered reading column (DIP):
/// left holds hanging tool/card icons, right holds scrollbar and the prompt anchor rail.
pub const MAIN_CONTENT_GUTTER: f32 = 32.0;
/// Extra horizontal width (DIP) granted to the bottom composer dock relative to the prose track.
pub const MAIN_CONTENT_COMPOSER_EXTRA: f32 = 32.0;
/// Default right panel width (DIP).
pub const RIGHT_PANEL_DEFAULT_WIDTH: f32 = 420.0;
/// User drag minimum for the right panel when space permits (DIP).
pub const RIGHT_PANEL_MIN_WIDTH: f32 = 360.0;
/// Minimum width for the right panel when rendered as a narrow overlay drawer (fits 3 tabs + close + window controls).
pub const RIGHT_PANEL_DRAWER_MIN_WIDTH: f32 = 392.0;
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

/// Active tab inside the right panel paper sheet (`改动` / `文件` / `会话`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RightPanelTab {
    Changes,
    Files,
    #[default]
    Session,
}

impl RightPanelTab {
    /// Backward-compatible alias for legacy `RightPanelTab::Info` references.
    #[allow(non_upper_case_globals)]
    pub const Info: Self = Self::Session;

    pub const ALL: [Self; 3] = [Self::Changes, Self::Files, Self::Session];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Changes => "改动",
            Self::Files => "文件",
            Self::Session => "会话",
        }
    }

    pub const fn index(self) -> usize {
        match self {
            Self::Changes => 0,
            Self::Files => 1,
            Self::Session => 2,
        }
    }

    pub const fn to_core_tab(self) -> Option<Self> {
        Some(self)
    }

    pub fn from_cli_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "changes" | "diff" => Some(Self::Changes),
            "files" | "file" => Some(Self::Files),
            "session" | "info" => Some(Self::Session),
            _ => None,
        }
    }
}

/// Minimum right-panel width (DIP) for rendering icon + label tabs in one header row.
pub const RIGHT_PANEL_HEADER_ICON_TEXT_MIN_WIDTH: f32 = 410.0;
/// Minimum right-panel width (DIP) for rendering compact text-only tabs alongside window controls.
pub const RIGHT_PANEL_HEADER_COMPACT_TEXT_MIN_WIDTH: f32 = 330.0;

/// Three-tier responsive header layout for the right inspector panel (P0 Red Line 10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RightPanelHeaderMode {
    /// `>= 410 DIP`: icon + text (`改动` / `文件` / `会话`).
    IconAndText,
    /// `330–409 DIP`: compact text-only tabs without icons.
    CompactText,
    /// `< 330 DIP`: compact second row for tabs so top row keeps Windows caption controls clear.
    StackedSecondRow,
}

/// Computes the right-panel tab strip layout tier from its available width in DIP.
pub fn right_panel_header_mode(right_panel_width: f32) -> RightPanelHeaderMode {
    if !right_panel_width.is_finite()
        || right_panel_width >= RIGHT_PANEL_HEADER_ICON_TEXT_MIN_WIDTH
    {
        RightPanelHeaderMode::IconAndText
    } else if right_panel_width >= RIGHT_PANEL_HEADER_COMPACT_TEXT_MIN_WIDTH {
        RightPanelHeaderMode::CompactText
    } else {
        RightPanelHeaderMode::StackedSecondRow
    }
}

/// Computes the smart initial right-panel tab when the user has not manually pinned a tab (`V4-21`).
pub const fn default_right_panel_tab(
    has_confirmed_changes: bool,
    is_remote: bool,
    has_active_thread: bool,
) -> RightPanelTab {
    if has_active_thread && has_confirmed_changes {
        RightPanelTab::Changes
    } else if is_remote {
        RightPanelTab::Session
    } else if has_active_thread {
        RightPanelTab::Files
    } else {
        RightPanelTab::Session
    }
}

/// Pure gate controlling whether `MarkChangesRead` may be dispatched automatically (P0 Red Line 9).
///
/// Never clears unread change badges when the main window is inactive/minimized/backgrounded or
/// while displaying a remote host thread.
pub const fn should_auto_mark_changes_read(
    window_active: bool,
    right_panel_visible: bool,
    active_tab: RightPanelTab,
    is_remote_display: bool,
) -> bool {
    window_active
        && right_panel_visible
        && !is_remote_display
        && matches!(active_tab, RightPanelTab::Changes)
}

/// Pure gate determining whether the user is actively viewing a thread in the foreground (`WO-029`).
///
/// Requires the main window to be active, the target thread to be the displayed thread, and no
/// blocking modal overlay to be obscuring the conversation.
pub const fn is_viewing_thread(
    window_active: bool,
    is_displayed: bool,
    blocking_modal: bool,
) -> bool {
    window_active && is_displayed && !blocking_modal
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

/// Active overlay drawer side when viewport width is below [`DRAWER_BREAKPOINT`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawerSide {
    Left,
    Right,
}

/// Which edge handle of the centered main conversation column is being dragged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainContentResizeSide {
    Left,
    Right,
}

/// Pure input parameters for computing the responsive paper layout metrics.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutInput {
    pub viewport_width: f32,
    pub viewport_height: f32,
    /// Explicit user preference for whether the left sidebar should be open when space allows.
    pub sidebar_user_open: bool,
    /// Explicit user preference for the right inspector panel:
    /// `None` follows responsive & empty-state defaults; `Some(v)` is an explicit user choice.
    pub right_panel_user_open: Option<bool>,
    /// True when the workbench temporarily suppressed an open right panel upon shrinking across
    /// `RIGHT_PANEL_AUTO_OPEN_MIN_VIEWPORT` (cleared when widening back or explicitly reopening).
    pub right_panel_narrow_suppressed: bool,
    /// True when no historical thread is active (new-thread empty state defaults to two columns).
    pub is_empty_state: bool,
    /// Active mutually exclusive overlay drawer in ultra-narrow mode (`< DRAWER_BREAKPOINT`).
    pub active_drawer: Option<DrawerSide>,
    /// Optional user-preferred left sidebar width (`None` follows responsive wide/compact defaults).
    pub sidebar_desired_width: Option<f32>,
    pub right_panel_desired_width: f32,
    /// Optional user-preferred centered conversation content width (`None` uses default `720` DIP).
    pub main_content_desired_width: Option<f32>,
    pub right_panel_tab: RightPanelTab,
    pub chrome_mode: WindowChromeMode,
}

/// Pure computed dimensions, drawer overlay flags, and chrome placement for one render frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutMetrics {
    pub outer_gap: f32,
    pub is_drawer_mode: bool,
    pub active_drawer: Option<DrawerSide>,
    pub sidebar_visible: bool,
    pub sidebar_is_drawer: bool,
    pub sidebar_auto_collapsed: bool,
    pub sidebar_user_open: bool,
    pub sidebar_width: f32,
    pub sidebar_resizable: bool,
    pub main_width: f32,
    pub main_content_width: f32,
    pub main_content_resizable: bool,
    pub right_panel_visible: bool,
    pub right_panel_is_drawer: bool,
    pub right_panel_auto_collapsed: bool,
    pub right_panel_user_open: Option<bool>,
    pub right_panel_width: f32,
    pub right_panel_resizable: bool,
    pub controls_slot: WindowControlsSlot,
    pub show_right_panel_close_x: bool,
}

/// Returns the responsive default left sidebar width (DIP) for `viewport_width`.
pub fn default_sidebar_width(viewport_width: f32) -> f32 {
    if viewport_width >= SIDEBAR_WIDE_BREAKPOINT {
        SIDEBAR_WIDE_WIDTH
    } else {
        SIDEBAR_COMPACT_WIDTH
    }
}

/// Normalizes a persisted or requested `sidebar_desired_width` (`None` = responsive default).
pub fn normalize_sidebar_desired_width(width: Option<f32>) -> Option<f32> {
    width
        .filter(|w| w.is_finite() && *w > 0.0)
        .map(|w| w.clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH).round())
}

/// Computes the maximum usable left sidebar width while protecting `MAIN_MIN_WIDTH`
/// and any docked right panel width.
pub fn max_sidebar_width(
    viewport_width: f32,
    right_panel_visible: bool,
    right_panel_width: f32,
) -> f32 {
    let vw = if viewport_width.is_finite() && viewport_width > 0.0 {
        viewport_width
    } else {
        1280.0
    };
    let inner_width = (vw - OUTER_GAP * 2.0).max(0.0);
    let right_footprint = if right_panel_visible && right_panel_width.is_finite() {
        right_panel_width.max(0.0) + OUTER_GAP
    } else {
        0.0
    };
    let avail = (inner_width - right_footprint - MAIN_MIN_WIDTH - OUTER_GAP)
        .max(0.0)
        .floor();
    SIDEBAR_MAX_WIDTH.min(avail).round()
}

/// Computes the effective left sidebar width for the current viewport cap without mutating
/// the user's stored `desired_width` preference.
pub fn effective_sidebar_width(
    desired_width: Option<f32>,
    default_width: f32,
    max_width: f32,
) -> f32 {
    let cap = if max_width.is_finite() && max_width > 0.0 {
        max_width.min(SIDEBAR_MAX_WIDTH).floor()
    } else {
        SIDEBAR_MIN_WIDTH
    };
    let min_avail = SIDEBAR_MIN_WIDTH.min(cap);
    let target = match desired_width {
        Some(w) if w.is_finite() => w,
        _ => default_width,
    };
    target.clamp(min_avail, cap).round()
}

/// Computes the maximum usable right-panel width for the current viewport and effective docked
/// left sidebar width (`0.0` when sidebar is collapsed).
pub fn max_right_panel_width_for_sidebar(viewport_width: f32, sidebar_width: f32) -> f32 {
    let vw = if viewport_width.is_finite() && viewport_width > 0.0 {
        viewport_width
    } else {
        1280.0
    };
    let inner_width = (vw - OUTER_GAP * 2.0).max(0.0);
    let left_footprint = if sidebar_width.is_finite() && sidebar_width > 0.0 {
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

/// Computes the maximum usable right-panel width for the current viewport and docked sidebar state,
/// matching `compute_layout`'s effective cap (`min(70% viewport, remaining space after MAIN_MIN_WIDTH)`).
pub fn max_right_panel_width(viewport_width: f32, sidebar_docked: bool) -> f32 {
    let vw = if viewport_width.is_finite() && viewport_width > 0.0 {
        viewport_width
    } else {
        1280.0
    };
    let sidebar_width = if !sidebar_docked {
        0.0
    } else {
        default_sidebar_width(vw)
    };
    max_right_panel_width_for_sidebar(vw, sidebar_width)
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

/// Normalizes a persisted or requested `main_content_desired_width` (`None` = default `720` DIP).
pub fn normalize_main_content_desired_width(width: Option<f32>) -> Option<f32> {
    width.filter(|w| w.is_finite() && *w > 0.0).map(|w| {
        w.clamp(MAIN_CONTENT_MIN_WIDTH, MAIN_CONTENT_MAX_PREF_WIDTH)
            .round()
    })
}

/// Maximum usable centered content width inside `main_width`, preserving left/right gutters
/// for hanging card chrome, scrollbar, and the prompt anchor rail.
pub fn max_main_content_width(main_width: f32) -> f32 {
    if !main_width.is_finite() || main_width <= 0.0 {
        return MAIN_CONTENT_DEFAULT_WIDTH;
    }
    (main_width - MAIN_CONTENT_GUTTER * 2.0).max(0.0).floor()
}

/// Returns `true` when `main_width` has enough room above `MAIN_CONTENT_MIN_WIDTH` for
/// user-controlled horizontal resizing.
pub fn main_content_resizable(main_width: f32) -> bool {
    main_width.is_finite() && max_main_content_width(main_width) > MAIN_CONTENT_MIN_WIDTH
}

/// Computes the effective centered conversation content width for the current `main_width`
/// without mutating the user's stored `desired_width` preference.
pub fn effective_main_content_width(desired_width: Option<f32>, main_width: f32) -> f32 {
    let max_avail = max_main_content_width(main_width);
    let min_avail = MAIN_CONTENT_MIN_WIDTH.min(max_avail);
    let target = match desired_width {
        Some(w) if w.is_finite() => w,
        _ => MAIN_CONTENT_DEFAULT_WIDTH,
    };
    target.clamp(min_avail, max_avail).round()
}

/// Computes the updated centered content width during a symmetric left/right edge drag,
/// clamping to `[min(MAIN_CONTENT_MIN_WIDTH, max_avail), max_avail]`.
pub fn symmetric_drag_main_content_width(
    start_width: f32,
    delta_x: f32,
    side: MainContentResizeSide,
    main_width: f32,
) -> f32 {
    let max_avail = max_main_content_width(main_width);
    let min_avail = MAIN_CONTENT_MIN_WIDTH.min(max_avail);
    let base = if start_width.is_finite() {
        start_width
    } else {
        MAIN_CONTENT_DEFAULT_WIDTH
    };
    let dx = if delta_x.is_finite() { delta_x } else { 0.0 };
    let signed_delta = match side {
        MainContentResizeSide::Right => dx * 2.0,
        MainContentResizeSide::Left => -dx * 2.0,
    };
    (base + signed_delta).clamp(min_avail, max_avail).round()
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

/// Computes the exact responsive paper layout metrics for the given viewport and state.
///
/// The computed `right_panel_width` intentionally ignores `input.right_panel_tab` so switching
/// between "信息", "改动", and "文件" causes zero width jitter.
pub fn compute_layout(input: &LayoutInput) -> LayoutMetrics {
    let _ = input.right_panel_tab;
    let vw = if input.viewport_width.is_finite() && input.viewport_width > 0.0 {
        input.viewport_width
    } else {
        1280.0
    };

    let inner_width = (vw - OUTER_GAP * 2.0).max(0.0);
    let is_drawer_mode = vw < DRAWER_BREAKPOINT;

    if is_drawer_mode {
        let active_drawer = input.active_drawer;
        let sidebar_visible = active_drawer == Some(DrawerSide::Left);
        let right_panel_visible = active_drawer == Some(DrawerSide::Right);

        let sidebar_width = if sidebar_visible {
            let max_left_drawer = (inner_width - 48.0).max(inner_width.min(200.0)).min(inner_width);
            effective_sidebar_width(
                input.sidebar_desired_width,
                SIDEBAR_COMPACT_WIDTH,
                max_left_drawer,
            )
        } else {
            0.0
        };

        let right_panel_width = if right_panel_visible {
            let max_right_drawer = (inner_width - 48.0)
                .max(inner_width.min(RIGHT_PANEL_DRAWER_MIN_WIDTH))
                .min(inner_width);
            let min_right_drawer = RIGHT_PANEL_DRAWER_MIN_WIDTH.min(max_right_drawer);
            let candidate = if input.right_panel_desired_width.is_finite() {
                input.right_panel_desired_width
            } else {
                RIGHT_PANEL_DEFAULT_WIDTH
            };
            candidate.clamp(min_right_drawer, max_right_drawer).round()
        } else {
            0.0
        };

        let controls_slot = window_controls_slot(input.chrome_mode, right_panel_visible);
        let show_right_panel_close_x = right_panel_visible;
        let sidebar_auto_collapsed = input.sidebar_user_open && !sidebar_visible;
        let right_panel_auto_collapsed = !right_panel_visible
            && (input.right_panel_user_open == Some(true)
                || (!input.is_empty_state && input.right_panel_user_open != Some(false)));

        return LayoutMetrics {
            outer_gap: OUTER_GAP,
            is_drawer_mode: true,
            active_drawer,
            sidebar_visible,
            sidebar_is_drawer: sidebar_visible,
            sidebar_auto_collapsed,
            sidebar_user_open: input.sidebar_user_open,
            sidebar_width,
            sidebar_resizable: false,
            main_width: inner_width,
            main_content_width: effective_main_content_width(
                input.main_content_desired_width,
                inner_width,
            ),
            main_content_resizable: main_content_resizable(inner_width),
            right_panel_visible,
            right_panel_is_drawer: right_panel_visible,
            right_panel_auto_collapsed,
            right_panel_user_open: input.right_panel_user_open,
            right_panel_width,
            right_panel_resizable: false,
            controls_slot,
            show_right_panel_close_x,
        };
    }

    let is_wide = vw >= RIGHT_PANEL_AUTO_OPEN_MIN_VIEWPORT;

    let right_panel_visible = if is_wide {
        match input.right_panel_user_open {
            Some(v) => v,
            None => !input.is_empty_state,
        }
    } else {
        match input.right_panel_user_open {
            Some(true) => !input.right_panel_narrow_suppressed,
            Some(false) | None => false,
        }
    };

    // Medium width (`[760, 1200)`): opening the right panel temporarily auto-collapses the left
    // sidebar so the center conversation sheet retains generous reading width.
    let sidebar_auto_collapsed = !is_wide && right_panel_visible && input.sidebar_user_open;
    let sidebar_visible = input.sidebar_user_open && !sidebar_auto_collapsed;

    let right_panel_auto_collapsed = !is_wide
        && !right_panel_visible
        && (input.right_panel_narrow_suppressed
            || (!input.is_empty_state && input.right_panel_user_open != Some(false)));

    let (sidebar_width, sidebar_resizable) = if !sidebar_visible {
        (0.0, false)
    } else {
        let max_side = max_sidebar_width(
            vw,
            right_panel_visible,
            if right_panel_visible {
                RIGHT_PANEL_MIN_WIDTH
            } else {
                0.0
            },
        );
        let effective = effective_sidebar_width(
            input.sidebar_desired_width,
            default_sidebar_width(vw),
            max_side,
        );
        (effective, max_side > SIDEBAR_MIN_WIDTH)
    };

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
        let max_avail = max_right_panel_width_for_sidebar(vw, sidebar_width);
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
        is_drawer_mode: false,
        active_drawer: None,
        sidebar_visible,
        sidebar_is_drawer: false,
        sidebar_auto_collapsed,
        sidebar_user_open: input.sidebar_user_open,
        sidebar_width,
        sidebar_resizable,
        main_width,
        main_content_width: effective_main_content_width(
            input.main_content_desired_width,
            main_width,
        ),
        main_content_resizable: main_content_resizable(main_width),
        right_panel_visible,
        right_panel_is_drawer: false,
        right_panel_auto_collapsed,
        right_panel_user_open: input.right_panel_user_open,
        right_panel_width,
        right_panel_resizable,
        controls_slot,
        show_right_panel_close_x,
    }
}

/// Stateful controller wrapping `compute_layout` for live resize, empty-state defaults,
/// medium-width adaptation, and ultra-narrow mutually exclusive drawers.
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutState {
    pub sidebar_user_open: bool,
    pub right_panel_user_open: Option<bool>,
    pub right_panel_narrow_suppressed: bool,
    pub is_empty_state: bool,
    pub active_drawer: Option<DrawerSide>,
    pub sidebar_desired_width: Option<f32>,
    pub right_panel_desired_width: f32,
    pub main_content_desired_width: Option<f32>,
    pub right_panel_tab: RightPanelTab,
    /// True once the user explicitly clicked a right-panel tab (or CLI `--tab` pinned a non-default tab).
    pub right_panel_tab_user_selected: bool,
    /// Tracks whether smart default initialization has checked CLI startup overrides.
    pub right_panel_smart_default_initialized: bool,
    pub sidebar_nav: SidebarNavSection,
    pub chrome_mode: WindowChromeMode,
    last_viewport_width: Option<f32>,
}

impl LayoutState {
    pub fn new(chrome_mode: WindowChromeMode) -> Self {
        Self {
            sidebar_user_open: true,
            right_panel_user_open: None,
            right_panel_narrow_suppressed: false,
            is_empty_state: false,
            active_drawer: None,
            sidebar_desired_width: None,
            right_panel_desired_width: RIGHT_PANEL_DEFAULT_WIDTH,
            main_content_desired_width: None,
            right_panel_tab: RightPanelTab::Session,
            right_panel_tab_user_selected: false,
            right_panel_smart_default_initialized: false,
            sidebar_nav: SidebarNavSection::Threads,
            chrome_mode,
            last_viewport_width: None,
        }
    }

    pub fn set_empty_state(&mut self, empty: bool) {
        self.is_empty_state = empty;
    }

    /// Updates responsive state when the window width crosses wide / medium / drawer breakpoints,
    /// preserving `sidebar_user_open` and `right_panel_user_open` for automatic restoration upon
    /// widening back.
    pub fn sync_viewport_width(&mut self, viewport_width: f32) {
        let vw = if viewport_width.is_finite() && viewport_width > 0.0 {
            viewport_width
        } else {
            1280.0
        };
        let is_wide = vw >= RIGHT_PANEL_AUTO_OPEN_MIN_VIEWPORT;
        let is_drawer = vw < DRAWER_BREAKPOINT;

        if let Some(prev) = self.last_viewport_width {
            let was_wide = prev >= RIGHT_PANEL_AUTO_OPEN_MIN_VIEWPORT;
            let was_drawer = prev < DRAWER_BREAKPOINT;
            // Crossing from wide into narrow temporarily suppresses right panel first without
            // erasing the user's explicit wide-mode preference.
            if was_wide && !is_wide && self.right_panel_user_open != Some(false) {
                self.right_panel_narrow_suppressed = true;
            }
            if !was_wide && is_wide {
                self.right_panel_narrow_suppressed = false;
            }
            if was_drawer != is_drawer {
                self.active_drawer = None;
            }
        } else if is_drawer {
            self.active_drawer = None;
        }
        if !is_drawer {
            self.active_drawer = None;
        }
        self.last_viewport_width = Some(vw);
    }

    /// Toggles the left sidebar (or left overlay drawer in ultra-narrow mode).
    pub fn toggle_sidebar(&mut self, viewport_width: f32) {
        let m = self.metrics(viewport_width, 900.0);
        if m.is_drawer_mode {
            self.active_drawer = if m.sidebar_visible {
                None
            } else {
                Some(DrawerSide::Left)
            };
            return;
        }
        if m.sidebar_visible {
            self.sidebar_user_open = false;
        } else {
            self.sidebar_user_open = true;
            // In medium width, reopening an auto-collapsed left sidebar closes the right panel so
            // both columns never crush the center sheet.
            if m.right_panel_visible && viewport_width < RIGHT_PANEL_AUTO_OPEN_MIN_VIEWPORT {
                self.right_panel_user_open = Some(false);
                self.right_panel_narrow_suppressed = false;
            }
        }
    }

    /// Explicitly ensures the left sidebar (or left overlay drawer) is visible.
    pub fn ensure_sidebar_visible(&mut self, viewport_width: f32) {
        let m = self.metrics(viewport_width, 900.0);
        if m.is_drawer_mode {
            self.active_drawer = Some(DrawerSide::Left);
            return;
        }
        self.sidebar_user_open = true;
        if m.right_panel_visible && viewport_width < RIGHT_PANEL_AUTO_OPEN_MIN_VIEWPORT {
            self.right_panel_user_open = Some(false);
            self.right_panel_narrow_suppressed = false;
        }
    }

    /// Toggles the right inspector panel (or right overlay drawer in ultra-narrow mode).
    pub fn toggle_right_panel(&mut self, viewport_width: f32) {
        let m = self.metrics(viewport_width, 900.0);
        if m.is_drawer_mode {
            self.active_drawer = if m.right_panel_visible {
                None
            } else {
                Some(DrawerSide::Right)
            };
            return;
        }
        self.right_panel_narrow_suppressed = false;
        self.right_panel_user_open = Some(!m.right_panel_visible);
    }

    /// Explicitly ensures the right inspector panel (or right overlay drawer) is visible.
    pub fn ensure_right_panel_visible(&mut self, viewport_width: f32) {
        let m = self.metrics(viewport_width, 900.0);
        if m.is_drawer_mode {
            self.active_drawer = Some(DrawerSide::Right);
            return;
        }
        self.right_panel_narrow_suppressed = false;
        self.right_panel_user_open = Some(true);
    }

    pub fn close_right_panel(&mut self, viewport_width: f32) {
        if viewport_width < DRAWER_BREAKPOINT {
            if self.active_drawer == Some(DrawerSide::Right) {
                self.active_drawer = None;
            }
            return;
        }
        self.right_panel_narrow_suppressed = false;
        self.right_panel_user_open = Some(false);
    }

    pub fn close_drawer(&mut self) -> bool {
        self.active_drawer.take().is_some()
    }

    pub fn close_drawer_if_narrow(&mut self, viewport_width: f32) -> bool {
        if viewport_width < DRAWER_BREAKPOINT {
            self.close_drawer()
        } else {
            false
        }
    }

    pub fn set_right_panel_width(&mut self, width: f32, viewport_width: f32) {
        self.right_panel_desired_width = clamp_right_panel_desired_width(width, viewport_width);
    }

    /// Updates right-panel width during live drag, clamping to the effective maximum available
    /// width from `compute_layout` so dragging past the left bound never creates a retreat dead zone.
    pub fn drag_right_panel_width(&mut self, width: f32, viewport_width: f32) {
        let m = self.metrics(viewport_width, 900.0);
        let max_avail = max_right_panel_width_for_sidebar(viewport_width, m.sidebar_width);
        let min_avail = RIGHT_PANEL_MIN_WIDTH.min(max_avail);
        let candidate = if width.is_finite() {
            width
        } else {
            RIGHT_PANEL_DEFAULT_WIDTH
        };
        self.right_panel_desired_width = candidate.clamp(min_avail, max_avail).round();
    }

    /// Sets or resets (`None`) the user's preferred left sidebar width (DIP).
    pub fn set_sidebar_width(&mut self, width: Option<f32>) {
        self.sidebar_desired_width = normalize_sidebar_desired_width(width);
    }

    /// Resets the left sidebar width back to responsive defaults (`None`).
    pub fn reset_sidebar_width(&mut self) {
        self.sidebar_desired_width = None;
    }

    /// Updates left sidebar width during a live right-edge drag, clamping to `[min_avail, cap]`.
    pub fn drag_sidebar_width(&mut self, width: f32, max_width: f32) -> f32 {
        let cap = if max_width.is_finite() && max_width > 0.0 {
            max_width.min(SIDEBAR_MAX_WIDTH).floor()
        } else {
            SIDEBAR_MIN_WIDTH
        };
        let min_avail = SIDEBAR_MIN_WIDTH.min(cap);
        let candidate = if width.is_finite() {
            width
        } else {
            SIDEBAR_WIDE_WIDTH
        };
        let next = candidate.clamp(min_avail, cap).round();
        self.sidebar_desired_width = Some(next);
        next
    }

    /// Sets or resets (`None`) the user's preferred centered conversation width (DIP).
    pub fn set_main_content_width(&mut self, width: Option<f32>) {
        self.main_content_desired_width = normalize_main_content_desired_width(width);
    }

    /// Resets the centered conversation width back to the default (`720` DIP).
    pub fn reset_main_content_width(&mut self) {
        self.main_content_desired_width = None;
    }

    /// Updates centered conversation width during a live symmetric edge drag.
    pub fn drag_main_content_width(
        &mut self,
        start_width: f32,
        delta_x: f32,
        side: MainContentResizeSide,
        main_width: f32,
    ) -> f32 {
        if !main_content_resizable(main_width) {
            return effective_main_content_width(self.main_content_desired_width, main_width);
        }
        let next = symmetric_drag_main_content_width(start_width, delta_x, side, main_width);
        self.main_content_desired_width = Some(next);
        next
    }

    pub fn set_right_panel_tab(&mut self, tab: RightPanelTab) {
        self.right_panel_tab = tab;
        self.right_panel_tab_user_selected = true;
        self.right_panel_smart_default_initialized = true;
    }

    /// Applies the smart default tab (`Changes` > local `Files` / remote `Session`) when the user
    /// has not manually selected a tab yet (`V4-21`).
    pub fn apply_smart_default_right_panel_tab(
        &mut self,
        has_confirmed_changes: bool,
        is_remote: bool,
        has_active_thread: bool,
    ) -> RightPanelTab {
        if !self.right_panel_smart_default_initialized {
            self.right_panel_smart_default_initialized = true;
            if self.right_panel_tab != RightPanelTab::Session {
                self.right_panel_tab_user_selected = true;
            }
        }
        if !self.right_panel_tab_user_selected {
            self.right_panel_tab =
                default_right_panel_tab(has_confirmed_changes, is_remote, has_active_thread);
        }
        self.right_panel_tab
    }

    pub fn set_sidebar_nav(&mut self, nav: SidebarNavSection) {
        self.sidebar_nav = nav;
    }

    pub fn metrics(&self, viewport_width: f32, viewport_height: f32) -> LayoutMetrics {
        compute_layout(&LayoutInput {
            viewport_width,
            viewport_height,
            sidebar_user_open: self.sidebar_user_open,
            right_panel_user_open: self.right_panel_user_open,
            right_panel_narrow_suppressed: self.right_panel_narrow_suppressed,
            is_empty_state: self.is_empty_state,
            active_drawer: self.active_drawer,
            sidebar_desired_width: self.sidebar_desired_width,
            right_panel_desired_width: self.right_panel_desired_width,
            main_content_desired_width: self.main_content_desired_width,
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

        state.toggle_sidebar(980.0);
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
        state.toggle_sidebar(1440.0);
        assert_eq!(max_right_panel_width(1440.0, false), 1008.0);
        state.drag_right_panel_width(1200.0, 1440.0);
        assert_eq!(state.right_panel_desired_width, 1008.0);
    }

    #[test]
    fn v4_15_empty_state_defaults_to_two_columns_and_allows_manual_open() {
        let mut state = LayoutState::new(WindowChromeMode::Custom);
        state.set_empty_state(true);
        state.sync_viewport_width(1440.0);

        let empty_wide = state.metrics(1440.0, 860.0);
        assert!(empty_wide.sidebar_visible);
        assert_eq!(empty_wide.sidebar_width, 288.0);
        assert!(!empty_wide.right_panel_visible);
        assert!(!empty_wide.right_panel_auto_collapsed);
        assert_eq!(empty_wide.right_panel_width, 0.0);
        assert_eq!(empty_wide.main_width, 1440.0 - 16.0 - 288.0 - 8.0);
        assert_eq!(empty_wide.controls_slot, WindowControlsSlot::ThreadHeader);

        // User explicitly clicks inspector toggle in empty state -> opens right panel.
        state.toggle_right_panel(1440.0);
        let opened = state.metrics(1440.0, 860.0);
        assert!(opened.sidebar_visible);
        assert!(opened.right_panel_visible);
        assert_eq!(opened.right_panel_width, 420.0);
        assert_eq!(opened.main_width, 700.0);
        assert_eq!(opened.controls_slot, WindowControlsSlot::RightPanelHeader);
    }

    #[test]
    fn v4_15_medium_width_collapses_sidebar_when_opening_right_panel_and_restores_on_close_or_widen() {
        let mut state = LayoutState::new(WindowChromeMode::Custom);
        state.sync_viewport_width(1440.0);

        // Medium width (980x720): right panel auto-collapses first, sidebar stays open.
        state.sync_viewport_width(980.0);
        let m_medium = state.metrics(980.0, 720.0);
        assert!(m_medium.sidebar_visible);
        assert!(m_medium.sidebar_user_open);
        assert!(!m_medium.sidebar_auto_collapsed);
        assert!(!m_medium.right_panel_visible);
        assert!(m_medium.right_panel_auto_collapsed);

        // User opens right panel at 980 -> sidebar temporarily collapses to protect main_width.
        state.toggle_right_panel(980.0);
        let m_right_open = state.metrics(980.0, 720.0);
        assert!(m_right_open.right_panel_visible);
        assert!(!m_right_open.sidebar_visible);
        assert!(m_right_open.sidebar_auto_collapsed);
        assert!(m_right_open.sidebar_user_open);
        assert!(m_right_open.main_width >= MAIN_MIN_WIDTH);
        assert_eq!(
            m_right_open.main_width,
            980.0 - 16.0 - m_right_open.right_panel_width - 8.0
        );

        // Closing right panel restores sidebar automatically because `sidebar_user_open == true`.
        state.close_right_panel(980.0);
        let m_after_close = state.metrics(980.0, 720.0);
        assert!(!m_after_close.right_panel_visible);
        assert!(m_after_close.sidebar_visible);
        assert!(!m_after_close.sidebar_auto_collapsed);

        // Reopen right panel at 980, then widen back to 1440 -> both restore cleanly to 3 columns.
        state.toggle_right_panel(980.0);
        assert!(!state.metrics(980.0, 720.0).sidebar_visible);
        state.sync_viewport_width(1440.0);
        let m_widened = state.metrics(1440.0, 860.0);
        assert!(m_widened.sidebar_visible);
        assert!(!m_widened.sidebar_auto_collapsed);
        assert!(m_widened.right_panel_visible);
        assert_eq!(m_widened.main_width, 700.0);
    }

    #[test]
    fn v4_15_ultra_narrow_640x480_uses_mutually_exclusive_drawers_and_restores_on_widen() {
        let mut state = LayoutState::new(WindowChromeMode::Custom);
        state.sync_viewport_width(1440.0);

        // Shrink to 640x480 -> enters drawer mode with neither drawer auto-opened.
        state.sync_viewport_width(640.0);
        let m_idle = state.metrics(640.0, 480.0);
        assert!(m_idle.is_drawer_mode);
        assert_eq!(m_idle.active_drawer, None);
        assert!(!m_idle.sidebar_visible);
        assert!(!m_idle.right_panel_visible);
        assert!(m_idle.sidebar_auto_collapsed);
        assert!(m_idle.right_panel_auto_collapsed);
        assert!(m_idle.sidebar_user_open);
        assert_eq!(m_idle.main_width, 640.0 - 16.0);
        assert_eq!(m_idle.controls_slot, WindowControlsSlot::ThreadHeader);

        // Open left drawer -> center sheet keeps full width; right drawer remains closed.
        state.toggle_sidebar(640.0);
        let m_left = state.metrics(640.0, 480.0);
        assert_eq!(m_left.active_drawer, Some(DrawerSide::Left));
        assert!(m_left.sidebar_visible);
        assert!(m_left.sidebar_is_drawer);
        assert!(!m_left.right_panel_visible);
        assert_eq!(m_left.sidebar_width, 256.0);
        assert_eq!(m_left.main_width, 624.0);
        assert_eq!(m_left.controls_slot, WindowControlsSlot::ThreadHeader);

        // Switching to right drawer auto-closes left drawer (strictly mutually exclusive).
        state.toggle_right_panel(640.0);
        let m_right = state.metrics(640.0, 480.0);
        assert_eq!(m_right.active_drawer, Some(DrawerSide::Right));
        assert!(!m_right.sidebar_visible);
        assert!(!m_right.sidebar_is_drawer);
        assert!(m_right.right_panel_visible);
        assert!(m_right.right_panel_is_drawer);
        assert!(!m_right.right_panel_resizable);
        assert!(m_right.right_panel_width >= RIGHT_PANEL_DRAWER_MIN_WIDTH);
        assert!(m_right.right_panel_width <= 640.0 - 16.0 - 48.0);
        assert_eq!(m_right.main_width, 624.0);
        assert_eq!(m_right.controls_slot, WindowControlsSlot::RightPanelHeader);
        assert!(m_right.show_right_panel_close_x);

        // Closing drawer via Esc/backdrop resets active_drawer while preserving user preferences.
        assert!(state.close_drawer());
        assert_eq!(state.metrics(640.0, 480.0).active_drawer, None);

        // Widening back to 1440x860 restores user's original three-column open preferences.
        state.sync_viewport_width(1440.0);
        let m_restored = state.metrics(1440.0, 860.0);
        assert!(!m_restored.is_drawer_mode);
        assert!(m_restored.sidebar_visible);
        assert!(m_restored.right_panel_visible);
        assert_eq!(m_restored.main_width, 700.0);
    }

    #[test]
    fn v4_15_explicit_user_close_survives_narrow_roundtrip() {
        let mut state = LayoutState::new(WindowChromeMode::Custom);
        state.sync_viewport_width(1440.0);
        state.toggle_sidebar(1440.0);
        state.close_right_panel(1440.0);
        assert!(!state.sidebar_user_open);
        assert_eq!(state.right_panel_user_open, Some(false));

        // Shrink to 640 and widen back to 1440: user's explicit closes remain honored.
        state.sync_viewport_width(640.0);
        state.sync_viewport_width(1440.0);
        let m = state.metrics(1440.0, 860.0);
        assert!(!m.sidebar_visible);
        assert!(!m.right_panel_visible);
        assert!(!m.sidebar_auto_collapsed);
        assert!(!m.right_panel_auto_collapsed);
    }

    #[test]
    fn v4_20_right_panel_tab_upgrade_cli_aliases_and_header_three_tier_breakpoints() {
        assert_eq!(RightPanelTab::Changes.label(), "改动");
        assert_eq!(RightPanelTab::Files.label(), "文件");
        assert_eq!(RightPanelTab::Session.label(), "会话");
        assert_eq!(RightPanelTab::Changes.index(), 0);
        assert_eq!(RightPanelTab::Files.index(), 1);
        assert_eq!(RightPanelTab::Session.index(), 2);

        // Legacy `--tab info` maps smoothly to `RightPanelTab::Session`.
        assert_eq!(RightPanelTab::Info, RightPanelTab::Session);
        assert_eq!(RightPanelTab::from_cli_str("info"), Some(RightPanelTab::Session));
        assert_eq!(RightPanelTab::from_cli_str("INFO"), Some(RightPanelTab::Session));
        assert_eq!(RightPanelTab::from_cli_str("session"), Some(RightPanelTab::Session));
        assert_eq!(RightPanelTab::from_cli_str("files"), Some(RightPanelTab::Files));
        assert_eq!(RightPanelTab::from_cli_str("changes"), Some(RightPanelTab::Changes));
        assert_eq!(RightPanelTab::from_cli_str("unknown"), None);

        // Three-tier responsive header breakpoints (P0 Red Line 10).
        assert_eq!(right_panel_header_mode(420.0), RightPanelHeaderMode::IconAndText);
        assert_eq!(right_panel_header_mode(410.0), RightPanelHeaderMode::IconAndText);
        assert_eq!(right_panel_header_mode(409.0), RightPanelHeaderMode::CompactText);
        assert_eq!(right_panel_header_mode(360.0), RightPanelHeaderMode::CompactText);
        assert_eq!(right_panel_header_mode(330.0), RightPanelHeaderMode::CompactText);
        assert_eq!(right_panel_header_mode(329.0), RightPanelHeaderMode::StackedSecondRow);
        assert_eq!(right_panel_header_mode(300.0), RightPanelHeaderMode::StackedSecondRow);
    }

    #[test]
    fn v4_21_smart_default_tab_respects_user_override_and_foreground_mark_read_gate() {
        assert_eq!(
            default_right_panel_tab(true, false, true),
            RightPanelTab::Changes
        );
        assert_eq!(
            default_right_panel_tab(true, true, true),
            RightPanelTab::Changes
        );
        assert_eq!(
            default_right_panel_tab(false, false, true),
            RightPanelTab::Files
        );
        assert_eq!(
            default_right_panel_tab(false, true, true),
            RightPanelTab::Session
        );
        assert_eq!(
            default_right_panel_tab(false, false, false),
            RightPanelTab::Session
        );

        let mut layout = LayoutState::new(WindowChromeMode::Custom);
        assert_eq!(
            layout.apply_smart_default_right_panel_tab(false, false, true),
            RightPanelTab::Files
        );
        assert_eq!(
            layout.apply_smart_default_right_panel_tab(true, false, true),
            RightPanelTab::Changes
        );
        assert_eq!(
            layout.apply_smart_default_right_panel_tab(false, true, true),
            RightPanelTab::Session
        );

        // Manual user selection locks the tab preference against subsequent thread switches.
        layout.set_right_panel_tab(RightPanelTab::Files);
        assert_eq!(
            layout.apply_smart_default_right_panel_tab(true, true, true),
            RightPanelTab::Files
        );

        // P0 Red Line 9: MarkChangesRead is strictly blocked when window is inactive or remote.
        assert!(should_auto_mark_changes_read(true, true, RightPanelTab::Changes, false));
        assert!(!should_auto_mark_changes_read(false, true, RightPanelTab::Changes, false));
        assert!(!should_auto_mark_changes_read(true, false, RightPanelTab::Changes, false));
        assert!(!should_auto_mark_changes_read(true, true, RightPanelTab::Files, false));
        assert!(!should_auto_mark_changes_read(true, true, RightPanelTab::Session, false));
        assert!(!should_auto_mark_changes_read(true, true, RightPanelTab::Changes, true));
    }

    #[test]
    fn wo_009_main_content_width_clamping_symmetric_drag_and_preference_preservation() {
        // Default follows 720 DIP when space allows and clamps cleanly on narrow main panes.
        assert_eq!(effective_main_content_width(None, 1200.0), 720.0);
        assert_eq!(effective_main_content_width(None, 784.0), 720.0);
        assert_eq!(effective_main_content_width(None, 600.0), 536.0);
        assert_eq!(effective_main_content_width(None, 420.0), 356.0);

        // Resizable gate requires headroom strictly above MAIN_CONTENT_MIN_WIDTH + 2*gutter (544).
        assert!(main_content_resizable(784.0));
        assert!(main_content_resizable(545.0));
        assert!(!main_content_resizable(544.0));
        assert!(!main_content_resizable(420.0));

        // Symmetric drag: pulling either edge outward widens by 2x delta_x, inward narrows by 2x.
        assert_eq!(
            symmetric_drag_main_content_width(720.0, 50.0, MainContentResizeSide::Right, 1200.0),
            820.0
        );
        assert_eq!(
            symmetric_drag_main_content_width(720.0, -50.0, MainContentResizeSide::Left, 1200.0),
            820.0
        );
        assert_eq!(
            symmetric_drag_main_content_width(720.0, -60.0, MainContentResizeSide::Right, 1200.0),
            600.0
        );
        assert_eq!(
            symmetric_drag_main_content_width(720.0, 60.0, MainContentResizeSide::Left, 1200.0),
            600.0
        );
        // Bounds clamp at [480, main_width - 64].
        assert_eq!(
            symmetric_drag_main_content_width(720.0, 500.0, MainContentResizeSide::Right, 1200.0),
            1136.0
        );
        assert_eq!(
            symmetric_drag_main_content_width(720.0, -500.0, MainContentResizeSide::Right, 1200.0),
            480.0
        );

        // Narrowing viewport/opening right panel clamps effective width without destroying preference.
        let mut state = LayoutState::new(WindowChromeMode::Custom);
        state.right_panel_user_open = Some(false);
        state.set_main_content_width(Some(1040.0));
        assert_eq!(state.main_content_desired_width, Some(1040.0));

        let wide = state.metrics(1600.0, 900.0);
        assert_eq!(wide.main_content_width, 1040.0);
        assert!(wide.main_content_resizable);

        // Narrow window clamps effective width, but stored preference remains 1040.
        let narrow = state.metrics(900.0, 720.0);
        assert!(narrow.main_content_width < 1040.0);
        assert_eq!(
            narrow.main_content_width,
            max_main_content_width(narrow.main_width)
        );
        assert_eq!(state.main_content_desired_width, Some(1040.0));

        // Widening back restores the exact 1040 DIP user preference.
        let restored = state.metrics(1600.0, 900.0);
        assert_eq!(restored.main_content_width, 1040.0);

        // Non-resizable drag does not corrupt stored preference.
        assert_eq!(
            state.drag_main_content_width(356.0, -40.0, MainContentResizeSide::Right, 420.0),
            356.0
        );
        assert_eq!(state.main_content_desired_width, Some(1040.0));

        // Reset restores None -> 720 DIP default.
        state.reset_main_content_width();
        assert_eq!(state.main_content_desired_width, None);
        assert_eq!(state.metrics(1600.0, 900.0).main_content_width, 720.0);
    }

    #[test]
    fn wo_024_sidebar_width_clamping_drag_reset_and_preference_preservation() {
        // Normalization clamps valid requests to [220, 480] and rejects invalid inputs.
        assert_eq!(normalize_sidebar_desired_width(None), None);
        assert_eq!(normalize_sidebar_desired_width(Some(0.0)), None);
        assert_eq!(normalize_sidebar_desired_width(Some(-50.0)), None);
        assert_eq!(normalize_sidebar_desired_width(Some(f32::NAN)), None);
        assert_eq!(normalize_sidebar_desired_width(Some(140.0)), Some(220.0));
        assert_eq!(normalize_sidebar_desired_width(Some(359.6)), Some(360.0));
        assert_eq!(normalize_sidebar_desired_width(Some(800.0)), Some(480.0));

        let mut state = LayoutState::new(WindowChromeMode::Custom);
        assert_eq!(state.sidebar_desired_width, None);

        // Default follows responsive breakpoints (288 wide, 256 compact).
        let wide_default = state.metrics(1440.0, 900.0);
        assert_eq!(wide_default.sidebar_width, SIDEBAR_WIDE_WIDTH);
        assert!(wide_default.sidebar_resizable);
        let compact_default = state.metrics(980.0, 720.0);
        assert_eq!(compact_default.sidebar_width, SIDEBAR_COMPACT_WIDTH);
        assert!(compact_default.sidebar_resizable);

        // User drags sidebar to 420 DIP on a wide viewport.
        let dragged = state.drag_sidebar_width(420.0, max_sidebar_width(1440.0, true, 360.0));
        assert_eq!(dragged, 420.0);
        assert_eq!(state.sidebar_desired_width, Some(420.0));
        let m_wide = state.metrics(1440.0, 900.0);
        assert_eq!(m_wide.sidebar_width, 420.0);
        assert!(m_wide.main_width >= MAIN_MIN_WIDTH);

        // Shrinking to 760 DIP clamps effective sidebar width to protect MAIN_MIN_WIDTH
        // WITHOUT overwriting the user's stored 420 DIP preference.
        state.sync_viewport_width(760.0);
        let m_narrow = state.metrics(760.0, 720.0);
        assert!(m_narrow.sidebar_visible);
        assert_eq!(m_narrow.sidebar_width, 376.0);
        assert_eq!(m_narrow.main_width, MAIN_MIN_WIDTH);
        assert_eq!(state.sidebar_desired_width, Some(420.0));

        // Ultra-narrow drawer mode also clamps without mutating preference and disables resize.
        state.sync_viewport_width(500.0);
        state.toggle_sidebar(500.0);
        let m_drawer = state.metrics(500.0, 480.0);
        assert!(m_drawer.sidebar_is_drawer);
        assert!(!m_drawer.sidebar_resizable);
        assert_eq!(m_drawer.sidebar_width, 420.0);
        assert_eq!(state.sidebar_desired_width, Some(420.0));

        // Widening back restores the exact 420 DIP preference.
        state.sync_viewport_width(1440.0);
        assert_eq!(state.metrics(1440.0, 900.0).sidebar_width, 420.0);

        // Reset restores None -> 288 DIP default on wide viewports.
        state.reset_sidebar_width();
        assert_eq!(state.sidebar_desired_width, None);
        assert_eq!(state.metrics(1440.0, 900.0).sidebar_width, SIDEBAR_WIDE_WIDTH);
    }

    #[test]
    fn wo_029_is_viewing_thread_requires_active_window_displayed_and_unblocked() {
        assert!(is_viewing_thread(true, true, false));
        assert!(!is_viewing_thread(false, true, false));
        assert!(!is_viewing_thread(true, false, false));
        assert!(!is_viewing_thread(true, true, true));
        assert!(!is_viewing_thread(false, false, true));
    }
}
