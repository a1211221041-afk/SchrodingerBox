//! Left navigation sidebar sheet (`288 DIP` wide / `256 DIP` compact, `r-2xl = 25 DIP`).

use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement, Styled,
    div, prelude::FluentBuilder as _, px, svg,
};
use gpui_kit_assets::IconName;
use workbench_core::layout::{SidebarNavSection, THREAD_HEADER_HEIGHT, WindowChromeMode};
use workbench_core::theme::ThemeMode;

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;
use crate::window::drag_spacer;

pub fn render_sidebar(
    theme: &GpuiTheme,
    width: f32,
    chrome_mode: WindowChromeMode,
    active_nav: SidebarNavSection,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let theme_icon = match theme.mode {
        ThemeMode::Dark => IconName::Sun,
        ThemeMode::Light => IconName::Moon,
    };

    div()
        .id("workbench-sidebar")
        .w(px(width))
        .h_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .rounded(theme.r_2xl)
        .bg(theme.panel)
        .border_1()
        .border_color(theme.line)
        .shadow(theme.sh_sm.clone())
        .overflow_hidden()
        // Brand row (48 DIP)
        .child(
            div()
                .h(px(THREAD_HEADER_HEIGHT))
                .px(px(14.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .flex_shrink_0()
                // Own geometric product mark (not Oryn's logo)
                .child(
                    div()
                        .w(px(24.))
                        .h(px(24.))
                        .rounded(theme.r_sm)
                        .bg(theme.ink)
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(theme.ink_fg)
                                .child("HW"),
                        ),
                )
                .child(
                    div()
                        .text_size(px(14.5))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child("Harness"),
                )
                .child(drag_spacer(chrome_mode))
                // Runtime Dark / Light theme switch
                .child(
                    div()
                        .id("btn-toggle-theme")
                        .w(px(28.))
                        .h(px(28.))
                        .rounded(theme.r_md)
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .text_color(theme.text_muted)
                        .hover(|s| s.bg(theme.hover).text_color(theme.text))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_theme(window, cx);
                        }))
                        .child(
                            svg()
                                .path(theme_icon.path())
                                .size(px(14.))
                                .text_color(theme.text_muted),
                        ),
                )
                // Collapse sidebar button
                .child(
                    div()
                        .id("btn-collapse-sidebar")
                        .w(px(28.))
                        .h(px(28.))
                        .rounded(theme.r_md)
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .text_color(theme.text_muted)
                        .hover(|s| s.bg(theme.hover).text_color(theme.text))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_sidebar(cx);
                        }))
                        .child(
                            svg()
                                .path(IconName::PanelLeftClose.path())
                                .size(px(14.))
                                .text_color(theme.text_muted),
                        ),
                )
                // Primary ink "+" button
                .child(
                    div()
                        .id("btn-new-thread")
                        .w(px(28.))
                        .h(px(28.))
                        .rounded(theme.r_md)
                        .bg(theme.ink)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            svg()
                                .path(IconName::Plus.path())
                                .size(px(14.))
                                .text_color(theme.ink_fg),
                        ),
                ),
        )
        // Search box & Inbox
        .child(
            div()
                .px(px(10.))
                .pb(px(6.))
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
                        .h(px(32.))
                        .px(px(10.))
                        .rounded(theme.r_md)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            svg()
                                .path(IconName::Search.path())
                                .size(px(13.))
                                .text_color(theme.text_faint),
                        )
                        .child(
                            div()
                                .flex_1()
                                .text_size(px(theme.typo.ui_sm_size))
                                .text_color(theme.text_faint)
                                .child("搜索"),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .child("Ctrl K"),
                        ),
                )
                .child(
                    div()
                        .h(px(32.))
                        .px(px(10.))
                        .rounded(theme.r_sm)
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .hover(|s| s.bg(theme.hover))
                        .child(
                            svg()
                                .path(IconName::Inbox.path())
                                .size(px(14.))
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .flex_1()
                                .text_size(px(theme.typo.ui_size))
                                .text_color(theme.text)
                                .child("收件箱"),
                        )
                        .child(count_pill(theme, "1")),
                ),
        )
        // Body: Threads or Projects shell outline
        .child(
            div()
                .flex_1()
                .px(px(10.))
                .py(px(4.))
                .flex()
                .flex_col()
                .gap(px(10.))
                .overflow_hidden()
                .when(active_nav == SidebarNavSection::Threads, |body| {
                    body.child(render_needs_you_section(theme))
                        .child(render_workspace_group(theme))
                })
                .when(active_nav == SidebarNavSection::Projects, |body| {
                    body.child(render_projects_outline(theme))
                }),
        )
        // Bottom floating capsule navigation ("线程" | "项目")
        .child(
            div()
                .px(px(10.))
                .pb(px(10.))
                .pt(px(6.))
                .flex_shrink_0()
                .child(
                    div()
                        .p(px(4.))
                        .rounded(theme.r_xl)
                        .bg(theme.floating)
                        .border_1()
                        .border_color(theme.line)
                        .shadow(theme.sh_xs.clone())
                        .flex()
                        .flex_row()
                        .gap(px(4.))
                        .child(nav_capsule_item(
                            "nav-threads",
                            IconName::MessageSquare,
                            SidebarNavSection::Threads,
                            active_nav == SidebarNavSection::Threads,
                            theme,
                            cx,
                        ))
                        .child(nav_capsule_item(
                            "nav-projects",
                            IconName::Folder,
                            SidebarNavSection::Projects,
                            active_nav == SidebarNavSection::Projects,
                            theme,
                            cx,
                        )),
                ),
        )
}

fn render_needs_you_section(theme: &GpuiTheme) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            div()
                .px(px(8.))
                .h(px(24.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(
                    svg()
                        .path(IconName::Hand.path())
                        .size(px(12.))
                        .text_color(theme.text_faint),
                )
                .child(
                    div()
                        .flex_1()
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text_faint)
                        .child("需要你"),
                )
                .child(count_pill(theme, "1")),
        )
        .child(
            div()
                .px(px(10.))
                .py(px(7.))
                .rounded(theme.r_sm)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .hover(|s| s.bg(theme.hover))
                .child(
                    div()
                        .w(px(7.))
                        .h(px(7.))
                        .rounded_full()
                        .bg(theme.brand)
                        .flex_shrink_0(),
                )
                .child(
                    div()
                        .flex_1()
                        .text_size(px(theme.typo.ui_sm_size))
                        .text_color(theme.text)
                        .truncate()
                        .child("M0 视觉对照与真机窗口核验"),
                ),
        )
}

fn render_workspace_group(theme: &GpuiTheme) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            div()
                .px(px(8.))
                .h(px(26.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(7.))
                .child(
                    div()
                        .w(px(18.))
                        .h(px(18.))
                        .rounded(theme.r_xs)
                        .bg(theme.accent_soft)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .text_size(px(10.))
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(theme.accent_ink)
                                .child("G"),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .truncate()
                        .child("gpui-harness-workbench"),
                )
                .child(count_pill(theme, "3")),
        )
        // Active thread row
        .child(
            div()
                .px(px(10.))
                .py(px(8.))
                .rounded(theme.r_lg)
                .bg(theme.active)
                .border_1()
                .border_color(theme.line)
                .flex()
                .flex_col()
                .gap(px(3.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .w(px(6.))
                                .h(px(6.))
                                .rounded_full()
                                .bg(theme.brand)
                                .flex_shrink_0(),
                        )
                        .child(
                            div()
                                .flex_1()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .truncate()
                                .child("M0 骨架：三栏纸面与深浅令牌"),
                        ),
                )
                .child(
                    div()
                        .pl(px(12.))
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .truncate()
                        .child("Windows MSVC 单 exe · 窗口控件"),
                ),
        )
        // Secondary skeleton rows
        .child(thread_skeleton_row(
            theme,
            "工具卡折叠与内联审批布局",
            "排期中 · M0-08",
        ))
        .child(thread_skeleton_row(
            theme,
            "Codex app-server 协议适配",
            "排期中 · M1-01",
        ))
}

fn render_projects_outline(theme: &GpuiTheme) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(
            div()
                .px(px(8.))
                .text_size(px(theme.typo.caption_size))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.text_faint)
                .child("本地工作区（M0 布局占位）"),
        )
        .child(
            div()
                .px(px(10.))
                .py(px(8.))
                .rounded(theme.r_lg)
                .bg(theme.active)
                .border_1()
                .border_color(theme.line)
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child("gpui-harness-workbench"),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .child("3 条会话 · 当前工作区"),
                ),
        )
}

fn thread_skeleton_row(theme: &GpuiTheme, title: &'static str, subtitle: &'static str) -> impl IntoElement {
    div()
        .px(px(10.))
        .py(px(7.))
        .rounded(theme.r_sm)
        .flex()
        .flex_col()
        .gap(px(2.))
        .hover(|s| s.bg(theme.hover))
        .child(
            div()
                .text_size(px(theme.typo.ui_sm_size))
                .text_color(theme.text_muted)
                .truncate()
                .child(title),
        )
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_faint)
                .truncate()
                .child(subtitle),
        )
}

fn count_pill(theme: &GpuiTheme, count: &'static str) -> impl IntoElement {
    div()
        .px(px(6.))
        .h(px(18.))
        .rounded(theme.r_sm)
        .border_1()
        .border_color(theme.line)
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_faint)
                .child(count),
        )
}

fn nav_capsule_item(
    id: &'static str,
    icon: IconName,
    section: SidebarNavSection,
    selected: bool,
    theme: &GpuiTheme,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let fg = if selected {
        theme.accent_ink
    } else {
        theme.text_muted
    };

    div()
        .id(id)
        .flex_1()
        .h(px(36.))
        .rounded(theme.r_lg)
        .cursor_pointer()
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(6.))
        .when(selected, |el| el.bg(theme.accent_soft))
        .when(!selected, |el| el.hover(|s| s.bg(theme.hover)))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.set_sidebar_nav(section, cx);
        }))
        .child(svg().path(icon.path()).size(px(14.)).text_color(fg))
        .child(
            div()
                .text_size(px(theme.typo.ui_sm_size))
                .font_weight(if selected {
                    gpui::FontWeight::SEMIBOLD
                } else {
                    gpui::FontWeight::MEDIUM
                })
                .text_color(fg)
                .child(section.label()),
        )
}
