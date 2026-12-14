//! Right paper sheet (`default 420 DIP`, `min 360 DIP`, sliding-pill "信息 / 改动" tabs).

use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement, Styled,
    Window, div, prelude::FluentBuilder as _, px, svg,
};
use gpui_kit_assets::IconName;
use workbench_core::layout::{
    LayoutMetrics, RightPanelTab, THREAD_HEADER_HEIGHT, WINDOW_CONTROL_SIZE, WindowChromeMode,
    WindowControlsSlot,
};
use workbench_core::theme::{ACCENT_HUE_DEG, TINT_HUE_DEG, ToolCategory};

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;
use crate::window::{drag_spacer, render_window_controls};

const TAB_ITEM_WIDTH: f32 = 76.0;
const TAB_TRACK_PAD: f32 = 3.0;
const TAB_ITEM_GAP: f32 = 2.0;

#[allow(clippy::too_many_arguments)]
pub fn render_right_panel(
    theme: &GpuiTheme,
    metrics: &LayoutMetrics,
    chrome_mode: WindowChromeMode,
    active_tab: RightPanelTab,
    slider_position: f32,
    viewport_width: f32,
    viewport_height: f32,
    window: &Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let slider_left = TAB_TRACK_PAD + slider_position * (TAB_ITEM_WIDTH + TAB_ITEM_GAP);
    let dpi_pct = (window.scale_factor() * 100.0).round() as i32;

    div()
        .id("workbench-right-panel")
        .w(px(metrics.right_panel_width))
        .h_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .rounded(theme.r_xl)
        .bg(theme.panel)
        .border_1()
        .border_color(theme.line)
        .shadow(theme.sh_sm.clone())
        .overflow_hidden()
        // 48 DIP tab bar + drag area + Windows controls (or panel close X in native titlebar mode)
        .child(
            div()
                .h(px(THREAD_HEADER_HEIGHT))
                .px(px(10.))
                .border_b_1()
                .border_color(theme.line)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .flex_shrink_0()
                // Sliding-pill segmented tab strip ("信息" | "改动")
                .child(
                    div()
                        .relative()
                        .p(px(TAB_TRACK_PAD))
                        .rounded(theme.r_md)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(TAB_ITEM_GAP))
                        .flex_shrink_0()
                        // Sliding active pill plate underneath tab labels
                        .child(
                            div()
                                .absolute()
                                .top(px(TAB_TRACK_PAD))
                                .left(px(slider_left))
                                .w(px(TAB_ITEM_WIDTH))
                                .h(px(28.))
                                .rounded(theme.r_sm)
                                .bg(match theme.mode {
                                    workbench_core::theme::ThemeMode::Dark => theme.active,
                                    workbench_core::theme::ThemeMode::Light => theme.panel,
                                })
                                .border_1()
                                .border_color(theme.line_strong)
                                .shadow(theme.sh_xs.clone()),
                        )
                        .child(tab_button(
                            "tab-right-info",
                            IconName::Info,
                            RightPanelTab::Info,
                            active_tab == RightPanelTab::Info,
                            theme,
                            cx,
                        ))
                        .child(tab_button(
                            "tab-right-changes",
                            IconName::GitCompare,
                            RightPanelTab::Changes,
                            active_tab == RightPanelTab::Changes,
                            theme,
                            cx,
                        )),
                )
                .child(drag_spacer(chrome_mode))
                // Windows caption controls occupy the right end when right panel is open in Custom chrome mode
                .when(
                    metrics.controls_slot == WindowControlsSlot::RightPanelHeader,
                    |header| header.child(render_window_controls(theme, window)),
                )
                // Native titlebar fallback keeps the explicit panel close X
                .when(metrics.show_right_panel_close_x, |header| {
                    header.child(
                        div()
                            .id("btn-close-right-panel")
                            .w(px(WINDOW_CONTROL_SIZE))
                            .h(px(WINDOW_CONTROL_SIZE))
                            .rounded(theme.r_md)
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .hover(|s| s.bg(theme.hover))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.close_right_panel(cx);
                            }))
                            .child(
                                svg()
                                    .path(IconName::X.path())
                                    .size(px(14.))
                                    .text_color(theme.text_muted),
                            ),
                    )
                }),
        )
        // Fixed-width tab content (switching tabs never alters panel width)
        .child(
            div()
                .flex_1()
                .min_h(px(0.))
                .p(px(16.))
                .flex()
                .flex_col()
                .gap(px(12.))
                .overflow_hidden()
                .when(active_tab == RightPanelTab::Info, |body| {
                    body.child(render_info_tab(
                        theme,
                        metrics,
                        chrome_mode,
                        viewport_width,
                        viewport_height,
                        dpi_pct,
                        cx,
                    ))
                })
                .when(active_tab == RightPanelTab::Changes, |body| {
                    body.child(render_changes_tab(theme))
                }),
        )
}

fn tab_button(
    id: &'static str,
    icon: IconName,
    tab: RightPanelTab,
    selected: bool,
    theme: &GpuiTheme,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let fg = if selected {
        theme.text
    } else {
        theme.text_muted
    };
    let icon_color = if selected {
        theme.accent_ink
    } else {
        theme.text_faint
    };

    div()
        .id(id)
        .relative()
        .w(px(TAB_ITEM_WIDTH))
        .h(px(28.))
        .rounded(theme.r_sm)
        .cursor_pointer()
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(5.))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.select_right_tab(tab, window, cx);
        }))
        .child(svg().path(icon.path()).size(px(13.)).text_color(icon_color))
        .child(
            div()
                .text_size(px(theme.typo.ui_sm_size))
                .font_weight(if selected {
                    gpui::FontWeight::SEMIBOLD
                } else {
                    gpui::FontWeight::MEDIUM
                })
                .text_color(fg)
                .child(tab.label()),
        )
}

fn render_info_tab(
    theme: &GpuiTheme,
    metrics: &LayoutMetrics,
    chrome_mode: WindowChromeMode,
    viewport_width: f32,
    viewport_height: f32,
    dpi_pct: i32,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let chrome_label = match chrome_mode {
        WindowChromeMode::Custom => "自绘无边框（WindowControlArea）",
        WindowChromeMode::Native => "原生系统标题栏回退",
    };

    div()
        .flex()
        .flex_col()
        .gap(px(12.))
        // Ready hero block (Oryn Info panel aesthetic)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.))
                .child(
                    div()
                        .w(px(40.))
                        .h(px(40.))
                        .rounded_full()
                        .bg(theme.good.opacity(0.16))
                        .border_1()
                        .border_color(theme.good.opacity(0.45))
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .child(div().w(px(16.)).h(px(16.)).rounded_full().bg(theme.good)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(18.))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child("就绪"),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .text_color(theme.text_muted)
                                .child("Harness Workbench · M0 骨架"),
                        ),
                ),
        )
        // Two-column big-number cards showing live runtime layout & DPI metrics
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(8.))
                .child(metric_card(
                    theme,
                    IconName::Activity,
                    "视口与缩放",
                    format!("{}×{}", viewport_width.round() as i32, viewport_height.round() as i32),
                    format!("DPI {}% · 缝距 {} DIP", dpi_pct, metrics.outer_gap as i32),
                ))
                .child(metric_card(
                    theme,
                    IconName::MemoryStick,
                    "右栏宽度",
                    format!("{} DIP", metrics.right_panel_width.round() as i32),
                    format!(
                        "左 {} / 中 {}",
                        metrics.sidebar_width.round() as i32,
                        metrics.main_width.round() as i32
                    ),
                )),
        )
        // Theme token inspection card
        .child(
            div()
                .rounded(theme.r_lg)
                .bg(theme.raised)
                .border_1()
                .border_color(theme.line)
                .p(px(12.))
                .flex()
                .flex_col()
                .gap(px(9.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child("D 稿青碧令牌"),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .child(format!("tint {TINT_HUE_DEG}° · accent {ACCENT_HUE_DEG}°")),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(swatch(theme, theme.bg))
                        .child(swatch(theme, theme.panel))
                        .child(swatch(theme, theme.raised))
                        .child(swatch(theme, theme.inset))
                        .child(swatch(theme, theme.brand))
                        .child(swatch(theme, theme.good))
                        .child(swatch(theme, theme.caution))
                        .child(swatch(theme, theme.bad))
                        .child(swatch(theme, theme.category_color(ToolCategory::Read)))
                        .child(swatch(theme, theme.category_color(ToolCategory::Web))),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .child(format!("窗框策略：{chrome_label}")),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .child("圆角回退 0.70：侧栏 25 · 纸面 22 · 工具卡 13 · 按钮 8 DIP"),
                ),
        )
        // Quick live verification actions
        .child(
            div()
                .rounded(theme.r_lg)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line)
                .p(px(10.))
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text_faint)
                        .child("实时调试操作"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(6.))
                        .child(
                            div()
                                .id("btn-info-toggle-theme")
                                .flex_1()
                                .h(px(30.))
                                .rounded(theme.r_md)
                                .bg(theme.panel)
                                .border_1()
                                .border_color(theme.line)
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(theme.hover))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.toggle_theme(window, cx);
                                }))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .text_color(theme.text)
                                        .child(format!("切至{}主题", theme.mode.toggle().label())),
                                ),
                        )
                        .child(
                            div()
                                .id("btn-info-reset-width")
                                .flex_1()
                                .h(px(30.))
                                .rounded(theme.r_md)
                                .bg(theme.panel)
                                .border_1()
                                .border_color(theme.line)
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(theme.hover))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.reset_right_panel_width(window, cx);
                                }))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .text_color(theme.text)
                                        .child("复位 420 DIP"),
                                ),
                        ),
                ),
        )
}

fn render_changes_tab(theme: &GpuiTheme) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child("改动预览（零抖宽验证）"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.good_ink)
                                .child("+42"),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.bad)
                                .child("-6"),
                        ),
                ),
        )
        .child(diff_preview_card(
            theme,
            "crates/core/src/layout.rs",
            "+ pub const RIGHT_PANEL_DEFAULT_WIDTH: f32 = 420.0;",
            "+ pub const RIGHT_PANEL_MIN_WIDTH: f32 = 360.0;",
            "- // legacy fixed width",
        ))
        .child(diff_preview_card(
            theme,
            "crates/app/src/window/mod.rs",
            "+ appears_transparent: config.chrome_mode == Custom",
            "+ .window_control_area(WindowControlArea::Max)",
            "- // no native fallback",
        ))
}

fn metric_card(
    theme: &GpuiTheme,
    icon: IconName,
    title: &'static str,
    value: String,
    subtitle: String,
) -> impl IntoElement {
    div()
        .flex_1()
        .min_w(px(0.))
        .rounded(theme.r_lg)
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line)
        .p(px(12.))
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.))
                .child(
                    svg()
                        .path(icon.path())
                        .size(px(12.))
                        .text_color(theme.text_faint),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .child(title),
                ),
        )
        .child(
            div()
                .text_size(px(19.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .child(value),
        )
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_muted)
                .truncate()
                .child(subtitle),
        )
}

fn swatch(theme: &GpuiTheme, color: gpui::Hsla) -> impl IntoElement {
    div()
        .w(px(18.))
        .h(px(18.))
        .rounded(theme.r_xs)
        .bg(color)
        .border_1()
        .border_color(theme.line_strong)
}

fn diff_preview_card(
    theme: &GpuiTheme,
    path: &'static str,
    added_a: &'static str,
    added_b: &'static str,
    removed: &'static str,
) -> impl IntoElement {
    div()
        .rounded(theme.r_lg)
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line)
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(
            div()
                .px(px(10.))
                .h(px(30.))
                .border_b_1()
                .border_color(theme.line)
                .flex()
                .items_center()
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text)
                        .truncate()
                        .child(path),
                ),
        )
        .child(
            div()
                .p(px(10.))
                .bg(theme.inset)
                .font(theme.fonts.mono_font.clone())
                .text_size(px(theme.typo.caption_size))
                .line_height(px(18.))
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(div().text_color(theme.good_ink).truncate().child(added_a))
                .child(div().text_color(theme.good_ink).truncate().child(added_b))
                .child(div().text_color(theme.bad).truncate().child(removed)),
        )
}
