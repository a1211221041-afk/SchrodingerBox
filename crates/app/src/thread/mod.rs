//! Center conversation paper sheet (`r-xl = 22 DIP`, `48 DIP` header, floating composer dock).

use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement, Styled,
    Window, div, prelude::FluentBuilder as _, px, svg,
};
use gpui_kit_assets::IconName;
use workbench_core::layout::{
    LayoutMetrics, THREAD_HEADER_HEIGHT, WindowChromeMode, WindowControlsSlot,
};
use workbench_core::theme::ToolCategory;

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;
use crate::window::{drag_spacer, render_window_controls};

pub fn render_thread_sheet(
    theme: &GpuiTheme,
    metrics: &LayoutMetrics,
    chrome_mode: WindowChromeMode,
    viewport_width: f32,
    viewport_height: f32,
    window: &Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let right_toggle_icon = if metrics.right_panel_visible {
        IconName::PanelRightClose
    } else {
        IconName::PanelRightOpen
    };

    div()
        .id("workbench-thread-sheet")
        .flex_1()
        .min_w(px(0.))
        .h_full()
        .flex()
        .flex_col()
        .rounded(theme.r_xl)
        .bg(theme.panel)
        .border_1()
        .border_color(theme.line)
        .shadow(theme.sh_sm.clone())
        .overflow_hidden()
        // 48 DIP thread header
        .child(
            div()
                .h(px(THREAD_HEADER_HEIGHT))
                .px(px(12.))
                .border_b_1()
                .border_color(theme.line)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .flex_shrink_0()
                // Reopen sidebar button when left sidebar is collapsed
                .when(!metrics.sidebar_visible, |header| {
                    header.child(
                        div()
                            .id("btn-reopen-sidebar")
                            .w(px(32.))
                            .h(px(32.))
                            .rounded(theme.r_md)
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .hover(|s| s.bg(theme.hover))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_sidebar(cx);
                            }))
                            .child(
                                svg()
                                    .path(IconName::PanelLeftOpen.path())
                                    .size(px(15.))
                                    .text_color(theme.text_muted),
                            ),
                    )
                })
                // Workspace / thread breadcrumb
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .min_w(px(0.))
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .text_color(theme.text_faint)
                                .child("gpui-harness-workbench"),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .text_color(theme.text_ghost)
                                .child("/"),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .truncate()
                                .child("M0 骨架：三栏纸面与深浅令牌"),
                        )
                        .child(
                            div()
                                .px(px(7.))
                                .h(px(20.))
                                .rounded(theme.r_xs)
                                .bg(theme.raised)
                                .border_1()
                                .border_color(theme.line)
                                .flex()
                                .items_center()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text_muted)
                                        .child("Codex"),
                                ),
                        ),
                )
                .child(drag_spacer(chrome_mode))
                // Right panel toggle button (accented when collapsed so narrow-window reopen is clear)
                .child(
                    div()
                        .id("btn-toggle-right-panel")
                        .h(px(32.))
                        .px(if metrics.right_panel_visible {
                            px(0.)
                        } else {
                            px(10.)
                        })
                        .when(metrics.right_panel_visible, |el| el.w(px(32.)))
                        .rounded(theme.r_md)
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .gap(px(5.))
                        .flex_shrink_0()
                        .when(!metrics.right_panel_visible, |el| {
                            el.bg(theme.accent_soft)
                                .border_1()
                                .border_color(theme.brand.opacity(0.35))
                        })
                        .when(metrics.right_panel_visible, |el| {
                            el.hover(|s| s.bg(theme.hover))
                        })
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_right_panel(window, cx);
                        }))
                        .child(
                            svg()
                                .path(right_toggle_icon.path())
                                .size(px(15.))
                                .text_color(if metrics.right_panel_visible {
                                    theme.text_muted
                                } else {
                                    theme.accent_ink
                                }),
                        )
                        .when(!metrics.right_panel_visible, |el| {
                            el.child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.accent_ink)
                                    .child("展开右栏"),
                            )
                        }),
                )
                // Windows caption controls relocate here when right panel is collapsed
                .when(
                    metrics.controls_slot == WindowControlsSlot::ThreadHeader,
                    |header| {
                        header
                            .child(div().w(px(1.)).h(px(16.)).bg(theme.line).mx(px(2.)))
                            .child(render_window_controls(theme, window))
                    },
                ),
        )
        // Conversation paper body (demonstrating prose, 13 DIP tool cards, recessed inset well, neutral user bubble)
        .child(
            div()
                .flex_1()
                .min_h(px(0.))
                .px(px(26.))
                .py(px(18.))
                .flex()
                .flex_col()
                .gap(px(12.))
                .overflow_hidden()
                // Assistant prose block (14.5 DIP / 1.7 line-height)
                .child(
                    div()
                        .text_size(px(theme.typo.prose_size))
                        .line_height(px(theme.typo.prose_line_height_dip()))
                        .text_color(theme.text)
                        .child("对话是摊在桌面上的一份工作记录。当前为 Harness Workbench M0 骨架实机视图，采用 Oryn v0.2.7 D 稿青碧默认令牌（tint 235° / accent 205°）、无模糊不透明四层材质与 0.70 比例圆角回退。"),
                )
                // Compact tool call cards (13 DIP radius, low-chroma category tiles)
                .child(tool_card_row(
                    theme,
                    ToolCategory::Read,
                    IconName::FileText,
                    "read",
                    "核对 Oryn D 稿深浅 sRGB 令牌与 0.70 圆角表",
                    "28 令牌",
                    theme.text_faint,
                ))
                .child(tool_card_row(
                    theme,
                    ToolCategory::Edit,
                    IconName::Pencil,
                    "edit",
                    "crates/core/src/layout.rs · 三栏纸面自适应纯函数",
                    "+312 -0",
                    theme.good_ink,
                ))
                // Expanded exec card with recessed --inset output well
                .child(
                    div()
                        .rounded(theme.r_lg)
                        .bg(theme.raised)
                        .border_1()
                        .border_color(theme.line)
                        .p(px(10.))
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.))
                                .child(category_tile(theme, ToolCategory::Exec, IconName::Terminal))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .child("exec"),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .text_color(theme.text_muted)
                                        .truncate()
                                        .child("cargo test --workspace && cargo build --release"),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.good_ink)
                                        .child("MSVC 1.100"),
                                )
                                .child(
                                    svg()
                                        .path(IconName::CircleCheck.path())
                                        .size(px(14.))
                                        .text_color(theme.good),
                                ),
                        )
                        .child(
                            div()
                                .rounded(theme.r_md)
                                .bg(theme.inset)
                                .border_1()
                                .border_color(theme.line)
                                .px(px(12.))
                                .py(px(10.))
                                .font(theme.fonts.mono_font.clone())
                                .text_size(px(theme.typo.code_size))
                                .line_height(px(theme.typo.code_line_height))
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .text_color(theme.text_muted)
                                        .child("target = x86_64-pc-windows-msvc · single exe workbench.exe"),
                                )
                                .child(
                                    div()
                                        .text_color(theme.good_ink)
                                        .child("PASS  theme::wcag_aa_contrast & radius_0_70_fallback"),
                                )
                                .child(
                                    div()
                                        .text_color(theme.good_ink)
                                        .child("PASS  layout::three_column_adaptive & narrow_1100x720_collapse"),
                                ),
                        ),
                )
                // Compact category token strip (shows remaining cat-web & cat-agent low-chroma tiles)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(category_chip(theme, ToolCategory::Web, IconName::Globe, "web"))
                        .child(category_chip(theme, ToolCategory::Agent, IconName::Bot, "agent"))
                        .child(
                            div()
                                .px(px(8.))
                                .h(px(24.))
                                .rounded(theme.r_sm)
                                .bg(theme.raised)
                                .border_1()
                                .border_color(theme.line)
                                .flex()
                                .items_center()
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.caution_ink)
                                        .child("caution"),
                                ),
                        )
                        .child(
                            div()
                                .px(px(8.))
                                .h(px(24.))
                                .rounded(theme.r_sm)
                                .bg(theme.raised)
                                .border_1()
                                .border_color(theme.line)
                                .flex()
                                .items_center()
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.bad)
                                        .child("bad"),
                                ),
                        ),
                )
                // Right-aligned neutral user bubble (no accent tint per Oryn D-draft)
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .justify_end()
                        .pt(px(4.))
                        .child(
                            div()
                                .px(px(14.))
                                .py(px(9.))
                                .rounded(theme.r_lg)
                                .bg(theme.raised)
                                .border_1()
                                .border_color(theme.line)
                                .text_size(px(theme.typo.ui_size))
                                .text_color(theme.text)
                                .child("切换到浅色或将窗口缩至 1100×720，核对右栏优先自动收起与页头窗口控件切换。"),
                        ),
                ),
        )
        // Floating composer dock (L2: r-xl = 22 DIP, opaque no-blur fallback + sh_md)
        .child(
            div()
                .px(px(18.))
                .pb(px(14.))
                .pt(px(6.))
                .flex_shrink_0()
                .child(
                    div()
                        .rounded(theme.r_xl)
                        .bg(theme.floating)
                        .border_1()
                        .border_color(theme.line)
                        .shadow(theme.sh_md.clone())
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .px(px(16.))
                                .pt(px(13.))
                                .pb(px(10.))
                                .flex()
                                .flex_col()
                                .gap(px(10.))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_size))
                                        .text_color(theme.text_faint)
                                        .child("输入下一条任务或指令…（M0-10 将接入完整多行中文 IME 输入）"),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(8.))
                                        .child(
                                            div()
                                                .px(px(9.))
                                                .h(px(26.))
                                                .rounded(theme.r_sm)
                                                .bg(theme.inset)
                                                .border_1()
                                                .border_color(theme.line)
                                                .flex()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .text_size(px(theme.typo.caption_size))
                                                        .text_color(theme.text_muted)
                                                        .child("Codex · high"),
                                                ),
                                        )
                                        .child(div().flex_1())
                                        // Accent teal send button ("需要你" / primary send)
                                        .child(
                                            div()
                                                .w(px(32.))
                                                .h(px(32.))
                                                .rounded(theme.r_md)
                                                .bg(theme.brand)
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .child(
                                                    svg()
                                                        .path(IconName::ArrowUp.path())
                                                        .size(px(15.))
                                                        .text_color(theme.brand_fg),
                                                ),
                                        ),
                                ),
                        )
                        // Bottom status strip (11 DIP text_faint)
                        .child(
                            div()
                                .px(px(16.))
                                .h(px(30.))
                                .border_t_1()
                                .border_color(theme.line)
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text_faint)
                                        .child(format!(
                                            "青碧主题 · {} · 视口 {}×{} DIP",
                                            theme.mode.label(),
                                            viewport_width.round() as i32,
                                            viewport_height.round() as i32
                                        )),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text_faint)
                                        .child(if metrics.right_panel_auto_collapsed {
                                            "窄窗模式 · 右栏已自动收起"
                                        } else {
                                            "三栏纸面 · 缝距 8 DIP"
                                        }),
                                ),
                        ),
                ),
        )
}

fn tool_card_row(
    theme: &GpuiTheme,
    category: ToolCategory,
    icon: IconName,
    verb: &'static str,
    summary: &'static str,
    stat: &'static str,
    stat_color: gpui::Hsla,
) -> impl IntoElement {
    div()
        .h(px(40.))
        .px(px(10.))
        .rounded(theme.r_lg)
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .child(category_tile(theme, category, icon))
        .child(
            div()
                .text_size(px(theme.typo.ui_sm_size))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .child(verb),
        )
        .child(
            div()
                .flex_1()
                .text_size(px(theme.typo.ui_sm_size))
                .text_color(theme.text_muted)
                .truncate()
                .child(summary),
        )
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(stat_color)
                .child(stat),
        )
        .child(
            svg()
                .path(IconName::CircleCheck.path())
                .size(px(14.))
                .text_color(theme.good),
        )
}

fn category_tile(theme: &GpuiTheme, category: ToolCategory, icon: IconName) -> impl IntoElement {
    div()
        .w(px(22.))
        .h(px(22.))
        .rounded(theme.r_xs)
        .bg(theme.category_tile_bg(category))
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .child(
            svg()
                .path(icon.path())
                .size(px(12.))
                .text_color(theme.category_color(category)),
        )
}

fn category_chip(
    theme: &GpuiTheme,
    category: ToolCategory,
    icon: IconName,
    label: &'static str,
) -> impl IntoElement {
    div()
        .h(px(24.))
        .px(px(7.))
        .rounded(theme.r_sm)
        .bg(theme.category_tile_bg(category))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.))
        .child(
            svg()
                .path(icon.path())
                .size(px(12.))
                .text_color(theme.category_color(category)),
        )
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.category_color(category))
                .child(label),
        )
}
