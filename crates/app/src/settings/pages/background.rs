use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement, Styled,
    Window, div, px,
};

use crate::settings::SettingsWindow;
use crate::theme::GpuiTheme;

use super::{render_kv_row, render_section_card};

pub fn render_page(
    theme: &GpuiTheme,
    window_view: &SettingsWindow,
    _window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let bg_enabled = window_view.snapshot().background_host_mode;

    div()
        .flex()
        .flex_col()
        .gap(px(14.))
        .child(
            render_section_card(theme, "关闭主窗口与后台被控模式")
                .child(render_kv_row(
                    theme,
                    "当前生命周期模式",
                    if bg_enabled {
                        "BackgroundHost（关窗隐藏至系统托盘）"
                    } else {
                        "DesktopCoupled（关窗即退出，零孤儿进程）"
                    },
                    false,
                ))
                .child(render_kv_row(
                    theme,
                    "关闭主窗口时设置窗行为",
                    "自动刷新未保存草稿并一并关闭，不留孤儿设置窗",
                    false,
                ))
                .child(
                    div()
                        .pt(px(4.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_muted)
                                .child("切换后立即同步主窗 ClosePolicy 与 Windows 托盘图标"),
                        )
                        .child(
                            div()
                                .id("settings-toggle-background-host")
                                .px(px(12.))
                                .h(px(30.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .bg(if bg_enabled { theme.ink } else { theme.inset })
                                .border_1()
                                .border_color(if bg_enabled {
                                    theme.ink
                                } else {
                                    theme.line_strong
                                })
                                .hover(|s| {
                                    if bg_enabled {
                                        s.opacity(0.9)
                                    } else {
                                        s.bg(theme.hover)
                                    }
                                })
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_background_host_mode(cx);
                                }))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(if bg_enabled {
                                            theme.ink_fg
                                        } else {
                                            theme.text
                                        })
                                        .child(if bg_enabled {
                                            "关闭后台托盘模式"
                                        } else {
                                            "开启后台托盘模式"
                                        }),
                                ),
                        ),
                ),
        )
        .child(
            render_section_card(theme, "阶段 3 扩展边界")
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .child("托盘提示细则、自启/退出策略等扩展项归阶段 3（WO-069）填充。"),
                ),
        )
}
