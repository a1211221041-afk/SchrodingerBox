//! Windows window configuration, native caption hit-testing controls, `--native-titlebar`
//! fallback, and native Win32 system tray controller (`M5-05`).

pub mod tray;

#[cfg(not(target_os = "windows"))]
use gpui::StatefulInteractiveElement;
use gpui::{
    AnyElement, App, Bounds, CursorStyle, Decorations, InteractiveElement, IntoElement,
    MouseButton, ParentElement, Pixels, ResizeEdge, Styled, Tiling,
    TitlebarOptions, Window, WindowBackgroundAppearance, WindowBounds, WindowControlArea,
    WindowKind, WindowOptions, div, point, prelude::FluentBuilder as _, px, size, svg,
};
use gpui_kit_assets::IconName;
use workbench_core::layout::{RightPanelTab, WindowChromeMode};
use workbench_core::process::LifecycleMode;
use workbench_core::theme::ThemeMode;

use crate::theme::GpuiTheme;

pub use tray::{TRAY_COMMAND_CHANNEL_CAPACITY, TrayCommand, TrayController};

pub(crate) const TOPBAR_HEIGHT: f32 = 44.;
pub(crate) const CAPTION_WIDTH: f32 = 46.;
const RESIZE_EDGE_THICKNESS: f32 = 5.;
const RESIZE_CORNER_SIZE: f32 = 10.;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backdrop {
    Acrylic,
    Mica,
    Opaque,
}

fn select_backdrop(setting: &str, legacy_mica: &str) -> Backdrop {
    match setting.trim().to_ascii_lowercase().as_str() {
        "blurred" | "acrylic" => Backdrop::Acrylic,
        "mica" => Backdrop::Mica,
        "opaque" => Backdrop::Opaque,
        // Mutter without a blur extension exposes readable windows behind us.
        _ if cfg!(target_os = "linux") => Backdrop::Opaque,
        _ => match legacy_mica.trim().to_ascii_lowercase().as_str() {
            "0" | "false" | "off" | "no" => Backdrop::Opaque,
            _ => Backdrop::Acrylic,
        },
    }
}

// Keep shell tint, initial creation and subsequent theme switches in sync.
static BACKDROP: std::sync::LazyLock<Backdrop> = std::sync::LazyLock::new(|| {
    if cfg!(any(windows, target_os = "linux")) {
        select_backdrop(
            &std::env::var("WORKBENCH_BACKDROP").unwrap_or_default(),
            &std::env::var("WORKBENCH_MICA").unwrap_or_default(),
        )
    } else {
        Backdrop::Opaque
    }
});

pub(crate) fn mica_enabled() -> bool {
    *BACKDROP != Backdrop::Opaque
}

pub(crate) fn backdrop(mode: ThemeMode, enabled: bool) -> WindowBackgroundAppearance {
    appearance_for(*BACKDROP, mode, enabled)
}

#[cfg(test)]
pub(crate) fn default_backdrop(mode: ThemeMode, enabled: bool) -> WindowBackgroundAppearance {
    appearance_for(select_backdrop("", ""), mode, enabled)
}

fn appearance_for(setting: Backdrop, mode: ThemeMode, enabled: bool) -> WindowBackgroundAppearance {
    match (enabled, setting, mode) {
        (false, _, _) | (_, Backdrop::Opaque, _) => WindowBackgroundAppearance::Opaque,
        (_, Backdrop::Acrylic, _) => WindowBackgroundAppearance::Blurred,
        (_, Backdrop::Mica, _) if !cfg!(windows) => WindowBackgroundAppearance::Blurred,
        (_, Backdrop::Mica, ThemeMode::Dark) => WindowBackgroundAppearance::MicaAltBackdrop,
        (_, Backdrop::Mica, ThemeMode::Light) => WindowBackgroundAppearance::MicaBackdrop,
    }
}

#[test]
fn backdrop_uses_platform_default_and_explicit_selection_overrides_legacy_switch() {
    let default = if cfg!(target_os = "linux") {
        Backdrop::Opaque
    } else {
        Backdrop::Acrylic
    };
    assert_eq!(select_backdrop("", ""), default);
    assert_eq!(select_backdrop("unknown", "1"), default);
    assert_eq!(select_backdrop(" Blurred ", "off"), Backdrop::Acrylic);
    assert_eq!(select_backdrop("", "0"), Backdrop::Opaque);
    assert_eq!(select_backdrop("mica", "0"), Backdrop::Mica);
    assert_eq!(select_backdrop(" Acrylic ", "off"), Backdrop::Acrylic);
    assert_eq!(select_backdrop("opaque", "1"), Backdrop::Opaque);
    for mode in [ThemeMode::Dark, ThemeMode::Light] {
        use WindowBackgroundAppearance::*;
        assert_eq!(appearance_for(Backdrop::Opaque, mode, true), Opaque);
        for value in ["blurred", "acrylic"] {
            assert_eq!(
                appearance_for(select_backdrop(value, "0"), mode, true),
                Blurred
            );
        }
        let mica = match (cfg!(windows), mode) {
            (true, ThemeMode::Dark) => MicaAltBackdrop,
            (true, ThemeMode::Light) => MicaBackdrop,
            (false, _) => Blurred,
        };
        assert_eq!(appearance_for(Backdrop::Mica, mode, true), mica);
    }
}

/// Product display brand name.
pub const APP_DISPLAY_NAME: &str = "薛定谔的魔盒";
/// ASCII product name for packaging and system metadata.
#[allow(dead_code)]
pub const APP_ENGLISH_NAME: &str = "SchrodingerBox";
/// Product short brand abbreviation.
#[allow(dead_code)]
pub const APP_SHORT_NAME: &str = "SB";
/// Product brand slogan displayed on the empty-state welcome hero.
pub const APP_SLOGAN: &str = "你永远不知道，你的下一个token会变成什么";
pub const SETTINGS_WINDOW_DEFAULT_WIDTH: f32 = 1755.0;
pub const SETTINGS_WINDOW_DEFAULT_HEIGHT: f32 = 1260.0;
pub const SETTINGS_WINDOW_MIN_WIDTH: f32 = 640.0;
pub const SETTINGS_WINDOW_MIN_HEIGHT: f32 = 460.0;
const SETTINGS_WINDOW_WORK_AREA_MARGIN: f32 = 48.0;

/// Formats the main or secondary window title (e.g. `外观与动效 — 薛定谔的魔盒`).
pub fn format_window_title(section: &str) -> String {
    let trimmed = section.trim();
    if trimmed.is_empty() {
        APP_DISPLAY_NAME.to_string()
    } else {
        format!("{trimmed} — {APP_DISPLAY_NAME}")
    }
}

/// Startup configuration parsed from CLI arguments and environment variables.
#[derive(Debug, Clone, PartialEq)]
pub struct LaunchConfig {
    pub theme: ThemeMode,
    pub theme_explicit: bool,
    pub width: f32,
    pub height: f32,
    pub chrome_mode: WindowChromeMode,
    pub initial_tab: RightPanelTab,
    pub sidebar_collapsed: bool,
    pub right_panel_override: Option<bool>,
    pub lifecycle_mode: LifecycleMode,
    pub lifecycle_mode_explicit: bool,
    pub watch_parent_pid: Option<u32>,
}

impl Default for LaunchConfig {
    fn default() -> Self {
        Self {
            theme: ThemeMode::Dark,
            theme_explicit: false,
            width: 1440.0,
            height: 860.0,
            chrome_mode: if cfg!(any(target_os = "linux", target_os = "macos")) {
                WindowChromeMode::Native
            } else {
                WindowChromeMode::Custom
            },
            initial_tab: RightPanelTab::Info,
            sidebar_collapsed: false,
            right_panel_override: None,
            lifecycle_mode: LifecycleMode::DesktopCoupled,
            lifecycle_mode_explicit: false,
            watch_parent_pid: None,
        }
    }
}

impl LaunchConfig {
    pub fn from_env_and_args() -> Self {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let native_env = std::env::var("WORKBENCH_NATIVE_TITLEBAR")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
        Self::parse_args(&args, native_env)
    }

    pub fn parse_args(args: &[String], native_env: bool) -> Self {
        let mut cfg = Self::default();
        if native_env {
            cfg.chrome_mode = WindowChromeMode::Native;
        }

        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--theme" => {
                    if let Some(val) = args.get(i + 1) {
                        if let Some(mode) = ThemeMode::from_cli_str(val) {
                            cfg.theme = mode;
                            cfg.theme_explicit = true;
                        }
                        i += 1;
                    }
                }
                "--width" => {
                    if let Some(val) = args.get(i + 1) {
                        if let Ok(w) = val.parse::<f32>() {
                            if w.is_finite() && (640.0..=3840.0).contains(&w) {
                                cfg.width = w;
                            }
                        }
                        i += 1;
                    }
                }
                "--height" => {
                    if let Some(val) = args.get(i + 1) {
                        if let Ok(h) = val.parse::<f32>() {
                            if h.is_finite() && (480.0..=2160.0).contains(&h) {
                                cfg.height = h;
                            }
                        }
                        i += 1;
                    }
                }
                "--native-titlebar" => {
                    cfg.chrome_mode = WindowChromeMode::Native;
                }
                "--custom-titlebar" => {
                    cfg.chrome_mode = WindowChromeMode::Custom;
                }
                "--tab" => {
                    if let Some(val) = args.get(i + 1) {
                        if let Some(tab) = RightPanelTab::from_cli_str(val) {
                            cfg.initial_tab = tab;
                        }
                        i += 1;
                    }
                }
                "--sidebar-collapsed" => {
                    cfg.sidebar_collapsed = true;
                }
                "--right-collapsed" => {
                    cfg.right_panel_override = Some(false);
                }
                "--right-open" => {
                    cfg.right_panel_override = Some(true);
                }
                "--lifecycle-mode" => {
                    if let Some(val) = args.get(i + 1) {
                        if let Some(mode) = LifecycleMode::from_cli_str(val) {
                            cfg.lifecycle_mode = mode;
                            cfg.lifecycle_mode_explicit = true;
                        }
                        i += 1;
                    }
                }
                "--watch-parent-pid" => {
                    if let Some(val) = args.get(i + 1) {
                        if let Ok(pid) = val.parse::<u32>()
                            && pid > 0
                        {
                            cfg.watch_parent_pid = Some(pid);
                        }
                        i += 1;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        cfg
    }
}

/// Builds GPUI `WindowOptions` supporting both custom borderless chrome and native OS titlebar fallback.
pub fn build_window_options(config: &LaunchConfig, cx: &App) -> WindowOptions {
    let bounds = Bounds::centered(None, size(px(config.width), px(config.height)), cx);
    let appears_transparent = config.chrome_mode == WindowChromeMode::Custom;
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_background: backdrop(config.theme, mica_enabled()),
        window_min_size: Some(size(px(640.), px(480.))),
        titlebar: Some(TitlebarOptions {
            title: Some(format_window_title("").into()),
            appears_transparent,
            traffic_light_position: None,
        }),
        kind: WindowKind::Normal,
        focus: true,
        show: true,
        ..Default::default()
    }
}

/// Pure template for the secondary Settings window (`WindowKind::Normal` + native titlebar),
/// separated from display centering so unit tests can verify P0 Red Line 5 invariants without
/// requiring a live Win32 display context.
pub(crate) fn settings_window_options_template(section_title: &str) -> WindowOptions {
    WindowOptions {
        window_bounds: None,
        window_min_size: Some(size(
            px(SETTINGS_WINDOW_MIN_WIDTH),
            px(SETTINGS_WINDOW_MIN_HEIGHT),
        )),
        titlebar: Some(TitlebarOptions {
            title: Some(format_window_title(section_title).into()),
            appears_transparent: false,
            traffic_light_position: None,
        }),
        kind: WindowKind::Normal,
        is_resizable: false,
        focus: true,
        show: true,
        ..Default::default()
    }
}

fn clamp_axis_to_work_area(default: f32, min: f32, work_area: f32) -> f32 {
    let available = (work_area - SETTINGS_WINDOW_WORK_AREA_MARGIN)
        .max(min)
        .min(work_area);
    default.min(available)
}

/// Computes centered secondary-window bounds clamped to the display's visible work area,
/// keeping a small breathing margin on compact screens without shrinking below the minimum
/// size (when the work area can hold it) or overflowing the screen bounds.
pub(crate) fn settings_window_bounds_for_work_area(
    visible_bounds: Option<Bounds<Pixels>>,
) -> Bounds<Pixels> {
    let default_size = size(
        px(SETTINGS_WINDOW_DEFAULT_WIDTH),
        px(SETTINGS_WINDOW_DEFAULT_HEIGHT),
    );
    let Some(work_area) = visible_bounds
        .filter(|b| f32::from(b.size.width) > 0.0 && f32::from(b.size.height) > 0.0)
    else {
        return Bounds {
            origin: point(px(0.), px(0.)),
            size: default_size,
        };
    };

    let width = clamp_axis_to_work_area(
        SETTINGS_WINDOW_DEFAULT_WIDTH,
        SETTINGS_WINDOW_MIN_WIDTH,
        f32::from(work_area.size.width),
    );
    let height = clamp_axis_to_work_area(
        SETTINGS_WINDOW_DEFAULT_HEIGHT,
        SETTINGS_WINDOW_MIN_HEIGHT,
        f32::from(work_area.size.height),
    );
    Bounds::centered_at(work_area.center(), size(px(width), px(height)))
}

/// Pure builder for secondary Settings `WindowOptions` given an optional display work area,
/// ensuring `window_min_size` never exceeds the clamped initial window bounds on tiny screens.
pub(crate) fn settings_window_options_for_work_area(
    section_title: &str,
    visible_bounds: Option<Bounds<Pixels>>,
) -> WindowOptions {
    let bounds = settings_window_bounds_for_work_area(visible_bounds);
    let mut options = settings_window_options_template(section_title);
    options.window_bounds = Some(WindowBounds::Windowed(bounds));
    options.window_min_size = Some(size(
        px(SETTINGS_WINDOW_MIN_WIDTH.min(f32::from(bounds.size.width))),
        px(SETTINGS_WINDOW_MIN_HEIGHT.min(f32::from(bounds.size.height))),
    ));
    options
}

/// Builds non-modal `WindowKind::Normal` options with native OS titlebar for the secondary
/// Settings window (`V4-22`, P0 Red Line 5: never `Dialog` or `PopUp`).
pub fn build_settings_window_options(section_title: &str, cx: &App) -> WindowOptions {
    let visible_bounds = cx
        .primary_display()
        .or_else(|| cx.displays().into_iter().next())
        .map(|display| display.visible_bounds());
    settings_window_options_for_work_area(section_title, visible_bounds)
}

/// Resolves the effective chrome mode from the configured preference and the compositor's actual
/// decoration mode. When the platform/compositor uses client-side decorations (`Decorations::Client`,
/// e.g. GNOME Wayland / Mutter), custom chrome is forced so the window always exposes drag &
/// min/max/close controls instead of having neither a system titlebar nor custom controls.
pub fn effective_chrome_mode(
    configured: WindowChromeMode,
    window: &Window,
) -> WindowChromeMode {
    resolve_chrome_mode(configured, window.window_decorations())
}

fn resolve_chrome_mode(
    configured: WindowChromeMode,
    decorations: Decorations,
) -> WindowChromeMode {
    match decorations {
        Decorations::Client { .. } => WindowChromeMode::Custom,
        Decorations::Server => configured,
    }
}

/// Returns whether a secondary window configured for native chrome must render an in-window
/// custom titlebar (e.g. under Linux Wayland/X11 CSD where the compositor provides no
/// server-side frame, drag area, or min/max/close buttons).
pub fn secondary_window_needs_custom_titlebar(window: &Window) -> bool {
    secondary_window_uses_custom_titlebar(window.window_decorations())
}

fn secondary_window_uses_custom_titlebar(decorations: Decorations) -> bool {
    resolve_chrome_mode(WindowChromeMode::Native, decorations) == WindowChromeMode::Custom
}

fn attach_drag_behavior(el: gpui::Div, chrome_mode: WindowChromeMode) -> gpui::Div {
    let el = el.when(chrome_mode == WindowChromeMode::Custom, |el| {
        el.window_control_area(WindowControlArea::Drag)
    });

    #[cfg(not(target_os = "windows"))]
    let el = el.when(chrome_mode == WindowChromeMode::Custom, |el| {
        el.on_mouse_down(MouseButton::Left, |event, window, cx| {
            cx.stop_propagation();
            if event.click_count >= 2 && window.is_resizable() {
                if window.is_fullscreen() {
                    window.toggle_fullscreen();
                } else {
                    window.zoom_window();
                }
            } else {
                window.start_window_move();
            }
        })
        .on_mouse_down(MouseButton::Right, |event, window, cx| {
            cx.stop_propagation();
            window.show_window_menu(event.position);
        })
    });

    el
}

/// Empty flexible spacer inside top bars that acts as a Windows `HTCAPTION` drag / double-click
/// maximize / Aero snap handle in custom chrome mode, and wires `start_window_move` /
/// `zoom_window` / `show_window_menu` on non-Windows platforms where `WindowControlArea` is not
/// intercepted by Win32 `WM_NCHITTEST`.
pub fn drag_spacer(chrome_mode: WindowChromeMode) -> impl IntoElement {
    attach_drag_behavior(div().flex_1().h_full().min_w(px(16.)), chrome_mode)
}

/// Renders a full-width client-side titlebar for secondary windows (such as Settings) when the
/// compositor uses client-side decorations (`Decorations::Client`).
///
/// Returns `None` under server-side decorations (Windows, macOS, X11/Wayland SSD) so the OS
/// native titlebar is never duplicated.
pub fn render_secondary_window_titlebar(
    id: &'static str,
    title: impl Into<gpui::SharedString>,
    theme: &GpuiTheme,
    window: &Window,
) -> Option<AnyElement> {
    if !secondary_window_needs_custom_titlebar(window) {
        return None;
    }

    let title_color = if window.is_window_active() {
        theme.text
    } else {
        theme.text_muted
    };

    let drag_region = attach_drag_behavior(
        div()
            .flex_1()
            .h_full()
            .min_w(px(16.))
            .pl(px(14.))
            .pr(px(8.))
            .flex()
            .items_center()
            .overflow_hidden(),
        WindowChromeMode::Custom,
    )
    .child(
        div()
            .truncate()
            .text_size(px(theme.typo.ui_size.max(15.)))
            .font_weight(gpui::FontWeight::MEDIUM)
            .text_color(title_color)
            .child(title.into()),
    );

    Some(
        div()
            .id(id)
            .w_full()
            .h(px(TOPBAR_HEIGHT))
            .flex_shrink_0()
            .bg(theme.inset)
            .border_b_1()
            .border_color(theme.line)
            .flex()
            .flex_row()
            .items_center()
            .child(drag_region)
            .child(render_window_controls(theme, window))
            .into_any_element(),
    )
}

/// Renders invisible outer edge/corner resize handles when the window uses client-side
/// decorations (e.g. Wayland compositors without server-side borders such as GNOME Mutter, or X11
/// CSD). No-ops on server-decorated windows (Windows, macOS, X11 SSD, Wayland SSD) as well as when
/// maximized or fullscreen.
pub fn render_client_resize_handles(window: &Window) -> Vec<AnyElement> {
    if !window.is_resizable() || window.is_maximized() || window.is_fullscreen() {
        return Vec::new();
    }
    let Decorations::Client { tiling } = window.window_decorations() else {
        return Vec::new();
    };

    client_resize_edges(tiling)
        .into_iter()
        .map(|edge| resize_handle(edge).into_any_element())
        .collect()
}

fn client_resize_edges(tiling: Tiling) -> Vec<ResizeEdge> {
    let mut edges = Vec::with_capacity(8);
    if !tiling.top {
        edges.push(ResizeEdge::Top);
    }
    if !tiling.bottom {
        edges.push(ResizeEdge::Bottom);
    }
    if !tiling.left {
        edges.push(ResizeEdge::Left);
    }
    if !tiling.right {
        edges.push(ResizeEdge::Right);
    }
    if !tiling.top && !tiling.left {
        edges.push(ResizeEdge::TopLeft);
    }
    if !tiling.top && !tiling.right {
        edges.push(ResizeEdge::TopRight);
    }
    if !tiling.bottom && !tiling.left {
        edges.push(ResizeEdge::BottomLeft);
    }
    if !tiling.bottom && !tiling.right {
        edges.push(ResizeEdge::BottomRight);
    }
    edges
}

fn resize_handle(edge: ResizeEdge) -> impl IntoElement {
    let e = px(RESIZE_EDGE_THICKNESS);
    let c = px(RESIZE_CORNER_SIZE);
    let (id, cursor) = match edge {
        ResizeEdge::Top => ("win-resize-top", CursorStyle::ResizeUpDown),
        ResizeEdge::Bottom => ("win-resize-bottom", CursorStyle::ResizeUpDown),
        ResizeEdge::Left => ("win-resize-left", CursorStyle::ResizeLeftRight),
        ResizeEdge::Right => ("win-resize-right", CursorStyle::ResizeLeftRight),
        ResizeEdge::TopLeft => ("win-resize-top-left", CursorStyle::ResizeUpLeftDownRight),
        ResizeEdge::TopRight => ("win-resize-top-right", CursorStyle::ResizeUpRightDownLeft),
        ResizeEdge::BottomLeft => (
            "win-resize-bottom-left",
            CursorStyle::ResizeUpRightDownLeft,
        ),
        ResizeEdge::BottomRight => (
            "win-resize-bottom-right",
            CursorStyle::ResizeUpLeftDownRight,
        ),
    };

    let base = div().id(id).absolute().cursor(cursor);
    let positioned = match edge {
        ResizeEdge::Top => base.top(px(0.)).left(c).right(c).h(e),
        ResizeEdge::Bottom => base.bottom(px(0.)).left(c).right(c).h(e),
        ResizeEdge::Left => base.left(px(0.)).top(c).bottom(c).w(e),
        ResizeEdge::Right => base.right(px(0.)).top(c).bottom(c).w(e),
        ResizeEdge::TopLeft => base.top(px(0.)).left(px(0.)).w(c).h(c),
        ResizeEdge::TopRight => base.top(px(0.)).right(px(0.)).w(c).h(c),
        ResizeEdge::BottomLeft => base.bottom(px(0.)).left(px(0.)).w(c).h(c),
        ResizeEdge::BottomRight => base.bottom(px(0.)).right(px(0.)).w(c).h(c),
    };

    positioned.on_mouse_down(MouseButton::Left, move |_, window, cx| {
        cx.stop_propagation();
        window.start_window_resize(edge);
    })
}

/// Renders the three 46 × 44 DIP Windows caption controls (Minimize, Maximize/Restore, Close).
///
/// Uses `WindowControlArea::Min / Max / Close` so `gpui-pre-windows` returns `HTMINBUTTON`,
/// `HTMAXBUTTON` (enabling native Windows 11 Snap Layouts flyout on hover), and `HTCLOSE`.
pub fn render_window_controls(theme: &GpuiTheme, window: &Window) -> impl IntoElement {
    let is_maximized = window.is_maximized() || window.is_fullscreen();
    let control_count = if window.is_resizable() { 3. } else { 2. };
    let is_active = window.is_window_active();
    let icon_color = if is_active {
        theme.text_muted
    } else {
        theme.text_ghost
    };
    let hover_bg = theme.hover;
    let hover_fg = theme.text;
    let close_hover_bg = theme.close_hover_bg();
    let close_hover_fg = theme.bad;

    let max_icon = if is_maximized {
        IconName::WindowRestore
    } else {
        IconName::WindowMaximize
    };

    div()
        .flex()
        .flex_row()
        .items_center()
        .w(px(control_count * CAPTION_WIDTH))
        .flex_shrink_0()
        .child(caption_button(
            "win-btn-min",
            IconName::WindowMinimize,
            WindowControlArea::Min,
            icon_color,
            hover_bg,
            hover_fg,
        ))
        .when(window.is_resizable(), |controls| {
            controls.child(caption_button(
                "win-btn-max",
                max_icon,
                WindowControlArea::Max,
                icon_color,
                hover_bg,
                hover_fg,
            ))
        })
        .child(caption_button(
            "win-btn-close",
            IconName::WindowClose,
            WindowControlArea::Close,
            icon_color,
            close_hover_bg,
            close_hover_fg,
        ))
}

#[allow(clippy::too_many_arguments)]
fn caption_button(
    id: &'static str,
    icon: IconName,
    area: WindowControlArea,
    fg: gpui::Hsla,
    hover_bg: gpui::Hsla,
    hover_fg: gpui::Hsla,
) -> impl IntoElement {
    let btn = div()
        .id(id)
        .w(px(CAPTION_WIDTH))
        .h(px(TOPBAR_HEIGHT))
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .text_color(fg)
        .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
        .window_control_area(area)
        .child(svg().path(icon.path()).size(px(14.)).text_color(fg));

    #[cfg(not(target_os = "windows"))]
    let btn = btn.cursor_pointer().on_click(move |_, window, cx| {
        cx.stop_propagation();
        match area {
            WindowControlArea::Min => window.minimize_window(),
            WindowControlArea::Max => {
                if window.is_fullscreen() {
                    window.toggle_fullscreen();
                } else {
                    window.zoom_window();
                }
            }
            WindowControlArea::Close => window.remove_window(),
            WindowControlArea::Drag => {}
        }
    });

    btn
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wo_072_default_chrome_matches_platform() {
        let mode = LaunchConfig::parse_args(&[], false).chrome_mode;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert_eq!(mode, WindowChromeMode::Native);
        #[cfg(windows)]
        assert_eq!(mode, WindowChromeMode::Custom);
    }

    #[test]
    fn cli_parser_supports_theme_dimensions_and_native_titlebar() {
        let args: Vec<String> = [
            "--theme",
            "light",
            "--width",
            "1100",
            "--height",
            "720",
            "--native-titlebar",
            "--tab",
            "changes",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        let cfg = LaunchConfig::parse_args(&args, false);
        assert_eq!(cfg.theme, ThemeMode::Light);
        assert_eq!(cfg.width, 1100.0);
        assert_eq!(cfg.height, 720.0);
        assert_eq!(cfg.chrome_mode, WindowChromeMode::Native);
        assert_eq!(cfg.initial_tab, RightPanelTab::Changes);
    }

    #[test]
    fn env_flag_enables_native_titlebar_unless_overridden() {
        let cfg = LaunchConfig::parse_args(&[], true);
        assert_eq!(cfg.chrome_mode, WindowChromeMode::Native);

        let override_args = vec!["--custom-titlebar".to_string()];
        let cfg_custom = LaunchConfig::parse_args(&override_args, true);
        assert_eq!(cfg_custom.chrome_mode, WindowChromeMode::Custom);
    }

    #[test]
    fn cli_parser_tracks_explicit_lifecycle_mode_override() {
        let default_cfg = LaunchConfig::parse_args(&[], false);
        assert_eq!(default_cfg.lifecycle_mode, LifecycleMode::DesktopCoupled);
        assert!(!default_cfg.lifecycle_mode_explicit);

        let bg_args = vec!["--lifecycle-mode".to_string(), "background_host".to_string()];
        let bg_cfg = LaunchConfig::parse_args(&bg_args, false);
        assert_eq!(bg_cfg.lifecycle_mode, LifecycleMode::BackgroundHost);
        assert!(bg_cfg.lifecycle_mode_explicit);
    }

    #[test]
    fn window_title_formatter_uses_sb_brand() {
        assert_eq!(APP_DISPLAY_NAME, "薛定谔的魔盒");
        assert_eq!(APP_SHORT_NAME, "SB");
        assert_eq!(APP_SLOGAN, "你永远不知道，你的下一个token会变成什么");
        assert_eq!(format_window_title(""), "薛定谔的魔盒");
        assert_eq!(format_window_title("   "), "薛定谔的魔盒");
        assert_eq!(format_window_title("外观与动效"), "外观与动效 — 薛定谔的魔盒");
    }

    #[test]
    fn settings_window_template_enforces_normal_non_modal_native_titlebar() {
        let opts = settings_window_options_template("外观与动效");
        assert_eq!(opts.kind, WindowKind::Normal);
        assert!(!opts.is_resizable);
        assert!(opts.focus);
        assert!(opts.show);
        assert_eq!(
            opts.window_min_size,
            Some(size(px(640.0), px(460.0)))
        );
        let titlebar = opts.titlebar.expect("native titlebar");
        assert!(!titlebar.appears_transparent);
        assert_eq!(
            titlebar.title.as_ref().map(|s| s.as_ref()),
            Some("外观与动效 — 薛定谔的魔盒")
        );
    }

    #[test]
    fn sb_ico_contains_all_six_required_dimensions() {
        const ICO: &[u8] = include_bytes!("../../assets/sb.ico");
        assert!(ICO.len() >= 6);
        assert_eq!(u16::from_le_bytes([ICO[0], ICO[1]]), 0);
        assert_eq!(u16::from_le_bytes([ICO[2], ICO[3]]), 1);
        let count = u16::from_le_bytes([ICO[4], ICO[5]]) as usize;
        assert_eq!(count, 6, ".ico must pack 6 frames (16/24/32/48/64/256)");
        assert!(ICO.len() >= 6 + count * 16);

        let mut dims = Vec::with_capacity(count);
        for idx in 0..count {
            let base = 6 + idx * 16;
            let w = match ICO[base] {
                0 => 256u16,
                n => u16::from(n),
            };
            let h = match ICO[base + 1] {
                0 => 256u16,
                n => u16::from(n),
            };
            assert_eq!(w, h, "icon frame #{idx} must be square");
            let bytes_in_res = u32::from_le_bytes([
                ICO[base + 8],
                ICO[base + 9],
                ICO[base + 10],
                ICO[base + 11],
            ]) as usize;
            let offset = u32::from_le_bytes([
                ICO[base + 12],
                ICO[base + 13],
                ICO[base + 14],
                ICO[base + 15],
            ]) as usize;
            assert!(bytes_in_res > 0);
            assert!(offset + bytes_in_res <= ICO.len());
            dims.push(w);
        }
        assert_eq!(dims, vec![16, 24, 32, 48, 64, 256]);
    }

    #[test]
    fn client_resize_edges_cover_all_eight_and_respect_tiling() {
        let untiled = client_resize_edges(Tiling::default());
        assert_eq!(
            untiled,
            vec![
                ResizeEdge::Top,
                ResizeEdge::Bottom,
                ResizeEdge::Left,
                ResizeEdge::Right,
                ResizeEdge::TopLeft,
                ResizeEdge::TopRight,
                ResizeEdge::BottomLeft,
                ResizeEdge::BottomRight,
            ]
        );

        let left_half = client_resize_edges(Tiling {
            top: true,
            bottom: true,
            left: true,
            right: false,
        });
        assert_eq!(left_half, vec![ResizeEdge::Right]);
    }

    #[test]
    fn resolve_chrome_mode_forces_custom_under_client_decorations() {
        assert_eq!(
            resolve_chrome_mode(
                WindowChromeMode::Native,
                Decorations::Client {
                    tiling: Tiling::default(),
                },
            ),
            WindowChromeMode::Custom
        );
        assert_eq!(
            resolve_chrome_mode(WindowChromeMode::Native, Decorations::Server),
            WindowChromeMode::Native
        );
        assert_eq!(
            resolve_chrome_mode(WindowChromeMode::Custom, Decorations::Server),
            WindowChromeMode::Custom
        );
    }

    #[test]
    fn secondary_window_uses_custom_titlebar_only_under_client_decorations() {
        assert!(secondary_window_uses_custom_titlebar(Decorations::Client {
            tiling: Tiling::default(),
        }));
        assert!(secondary_window_uses_custom_titlebar(Decorations::Client {
            tiling: Tiling::tiled(),
        }));
        assert!(!secondary_window_uses_custom_titlebar(Decorations::Server));
    }

    #[test]
    fn settings_window_default_size_is_1_5x_and_centered_on_large_displays() {
        assert_eq!(SETTINGS_WINDOW_DEFAULT_WIDTH, 1755.0);
        assert_eq!(SETTINGS_WINDOW_DEFAULT_HEIGHT, 1260.0);

        // A large display fits the full window. Full HD constrains just the height.
        let full_hd = settings_window_bounds_for_work_area(Some(Bounds::new(
            point(px(0.), px(0.)),
            size(px(1920.), px(1080.)),
        )));
        assert_eq!(full_hd.size, size(px(1755.), px(1032.)));
        assert_eq!(full_hd.origin, point(px(82.5), px(24.)));

        let large = settings_window_bounds_for_work_area(Some(Bounds::new(
            point(px(0.), px(0.)),
            size(px(2560.), px(1440.)),
        )));
        assert_eq!(large.size, size(px(1755.), px(1260.)));
        assert_eq!(large.origin, point(px(402.5), px(90.)));

        // Missing display falls back to default 1.5x size at origin.
        let no_display = settings_window_bounds_for_work_area(None);
        assert_eq!(no_display.size, size(px(1755.), px(1260.)));
        assert_eq!(no_display.origin, point(px(0.), px(0.)));
    }

    #[test]
    fn settings_window_bounds_clamp_and_center_on_compact_displays() {
        // 1366x768: both axes clamp to the work area minus margin.
        let work_1366 = Bounds::new(point(px(0.), px(0.)), size(px(1366.), px(768.)));
        let b_1366 = settings_window_bounds_for_work_area(Some(work_1366));
        assert_eq!(b_1366.size, size(px(1318.), px(720.)));
        assert_eq!(b_1366.origin, point(px(24.), px(24.)));
        assert!(b_1366.origin.x >= work_1366.origin.x);
        assert!(b_1366.origin.y >= work_1366.origin.y);
        assert!(b_1366.origin.x + b_1366.size.width <= work_1366.origin.x + work_1366.size.width);
        assert!(b_1366.origin.y + b_1366.size.height <= work_1366.origin.y + work_1366.size.height);

        // 1280x720: height clamps to 672, centered without overflowing.
        let work_1280 = Bounds::new(point(px(0.), px(0.)), size(px(1280.), px(720.)));
        let b_1280 = settings_window_bounds_for_work_area(Some(work_1280));
        assert_eq!(b_1280.size, size(px(1232.), px(672.)));
        assert_eq!(b_1280.origin, point(px(24.), px(24.)));

        // 1024x600: both axes clamp while staying above minimum size.
        let work_1024 = Bounds::new(point(px(0.), px(0.)), size(px(1024.), px(600.)));
        let b_1024 = settings_window_bounds_for_work_area(Some(work_1024));
        assert_eq!(b_1024.size, size(px(976.), px(552.)));
        assert_eq!(b_1024.origin, point(px(24.), px(24.)));

        // Work area just above minimum size: preserves minimum size without overflowing.
        let work_tight = Bounds::new(point(px(0.), px(0.)), size(px(660.), px(470.)));
        let b_tight = settings_window_bounds_for_work_area(Some(work_tight));
        assert_eq!(
            b_tight.size,
            size(px(SETTINGS_WINDOW_MIN_WIDTH), px(SETTINGS_WINDOW_MIN_HEIGHT))
        );
        assert_eq!(b_tight.origin, point(px(10.), px(5.)));

        // Non-zero origin (secondary monitor or top panel offset): stays inside work area.
        let work_offset = Bounds::new(point(px(1920.), px(28.)), size(px(1280.), px(692.)));
        let b_offset = settings_window_bounds_for_work_area(Some(work_offset));
        assert_eq!(b_offset.size, size(px(1232.), px(644.)));
        assert_eq!(b_offset.origin, point(px(1944.), px(52.)));

        // Pathological display smaller than min size: never overflows display bounds.
        let work_tiny = Bounds::new(point(px(0.), px(0.)), size(px(500.), px(400.)));
        let b_tiny = settings_window_bounds_for_work_area(Some(work_tiny));
        assert_eq!(b_tiny.size, size(px(500.), px(400.)));
        assert_eq!(b_tiny.origin, point(px(0.), px(0.)));
    }

    #[test]
    fn settings_window_options_keep_min_size_within_clamped_bounds() {
        // Normal display keeps full 640x460 min size and 1755x1032 initial bounds.
        let normal = settings_window_options_for_work_area(
            "外观与动效",
            Some(Bounds::new(point(px(0.), px(0.)), size(px(1920.), px(1080.)))),
        );
        assert!(!normal.is_resizable);
        assert_eq!(
            normal.window_bounds,
            Some(WindowBounds::Windowed(Bounds::new(
                point(px(82.5), px(24.)),
                size(px(1755.), px(1032.)),
            )))
        );
        assert_eq!(
            normal.window_min_size,
            Some(size(px(SETTINGS_WINDOW_MIN_WIDTH), px(SETTINGS_WINDOW_MIN_HEIGHT)))
        );

        // Compact 1280x720 clamps height to 672 while keeping 640x460 min size.
        let compact = settings_window_options_for_work_area(
            "外观与动效",
            Some(Bounds::new(point(px(0.), px(0.)), size(px(1280.), px(720.)))),
        );
        assert_eq!(
            compact.window_bounds,
            Some(WindowBounds::Windowed(Bounds::new(
                point(px(24.), px(24.)),
                size(px(1232.), px(672.)),
            )))
        );
        assert_eq!(
            compact.window_min_size,
            Some(size(px(SETTINGS_WINDOW_MIN_WIDTH), px(SETTINGS_WINDOW_MIN_HEIGHT)))
        );

        // Single-axis tiny work area only shrinks the conflicting min-size axis.
        let narrow = settings_window_options_for_work_area(
            "外观与动效",
            Some(Bounds::new(point(px(0.), px(0.)), size(px(500.), px(720.)))),
        );
        assert_eq!(
            narrow.window_bounds,
            Some(WindowBounds::Windowed(Bounds::new(
                point(px(0.), px(24.)),
                size(px(500.), px(672.)),
            )))
        );
        assert_eq!(
            narrow.window_min_size,
            Some(size(px(500.), px(SETTINGS_WINDOW_MIN_HEIGHT)))
        );

        // Tiny work area smaller than min size on both axes clamps window_min_size too.
        let tiny = settings_window_options_for_work_area(
            "外观与动效",
            Some(Bounds::new(point(px(0.), px(0.)), size(px(500.), px(400.)))),
        );
        assert_eq!(
            tiny.window_bounds,
            Some(WindowBounds::Windowed(Bounds::new(
                point(px(0.), px(0.)),
                size(px(500.), px(400.)),
            )))
        );
        assert!(!tiny.is_resizable);
        assert_eq!(tiny.window_min_size, Some(size(px(500.), px(400.))));
    }
}
