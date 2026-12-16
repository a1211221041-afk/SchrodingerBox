use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement, Styled,
    Window, div, prelude::FluentBuilder as _, px, svg,
};
use gpui_kit_assets::IconName;
use workbench_core::theme::ThemeMode;

use crate::settings::SettingsWindow;
use crate::theme::GpuiTheme;

use super::{render_kv_row, render_section_card};

pub fn render_page(
    theme: &GpuiTheme,
    window_view: &SettingsWindow,
    _window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let current_mode = window_view.snapshot().theme_mode;

    div()
        .flex()
        .flex_col()
        .gap(px(14.))
        .child(
            render_section_card(theme, "主题模式")
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .child("在主窗口、设置窗口以及托盘重建窗口间实时共享并持久化。"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(10.))
                        .child(theme_option_card(
                            "settings-theme-dark",
                            ThemeMode::Dark,
                            "深色 (Zinc Dark)",
                            "低眩光深灰纸面与高对比前景",
                            IconName::Moon,
                            current_mode == ThemeMode::Dark,
                            theme,
                            cx,
                        ))
                        .child(theme_option_card(
                            "settings-theme-light",
                            ThemeMode::Light,
                            "浅色 (Zinc Light)",
                            "干净中性浅色纸面与清晰边框",
                            IconName::Sun,
                            current_mode == ThemeMode::Light,
                            theme,
                            cx,
                        )),
                ),
        )
        .child(
            render_section_card(theme, "字体栈与低干扰策略")
                .child(render_kv_row(
                    theme,
                    "UI 字体",
                    theme.fonts.ui_font.family.clone(),
                    false,
                ))
                .child(render_kv_row(
                    theme,
                    "等宽字体",
                    theme.fonts.mono_font.family.clone(),
                    true,
                ))
                .child(render_kv_row(
                    theme,
                    "流式文本动效",
                    "已关闭逐词淡入（Zero Motion）",
                    false,
                ))
                .child(render_kv_row(
                    theme,
                    "输入光标空闲策略",
                    "5 秒无输入自动停止闪烁",
                    false,
                )),
        )
}

#[allow(clippy::too_many_arguments)]
fn theme_option_card(
    id: &'static str,
    mode: ThemeMode,
    title: &'static str,
    desc: &'static str,
    icon: IconName,
    selected: bool,
    theme: &GpuiTheme,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    div()
        .id(id)
        .flex_1()
        .p(px(12.))
        .rounded(theme.r_control)
        .cursor_pointer()
        .bg(if selected { theme.active } else { theme.inset })
        .border_1()
        .border_color(if selected {
            theme.brand
        } else {
            theme.line
        })
        .hover(|s| s.bg(theme.hover))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.select_theme_mode(mode, window, cx);
        }))
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(svg().path(icon.path()).size(px(14.)).text_color(theme.text))
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child(title),
                        ),
                )
                .when(selected, |row| {
                    row.child(
                        svg()
                            .path(IconName::Check.path())
                            .size(px(14.))
                            .text_color(theme.brand),
                    )
                }),
        )
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_muted)
                .child(desc),
        )
}
