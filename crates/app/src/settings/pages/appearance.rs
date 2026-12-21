use gpui::{
    Context, Hsla, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement,
    Styled, Window, div, prelude::FluentBuilder as _, px, rgb, svg,
};
use gpui_kit_assets::IconName;
use workbench_core::theme::{ColorPalette, ThemeMode};

use crate::settings::SettingsWindow;
use crate::theme::{
    CodeFontSize, GpuiTheme, MotionPreference, ProseFontSize, SessionNavMode, UiDensity,
    current_ui_preferences,
};

use super::{render_choice_pill, render_field_label, render_kv_row, render_section_card};

pub fn render_page(
    theme: &GpuiTheme,
    window_view: &SettingsWindow,
    _window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let current_mode = window_view.snapshot().theme_mode;
    let prefs = current_ui_preferences(cx);
    let fh_dark = window_view.focus_rings().handle("settings-theme-dark", cx);
    let fh_light = window_view.focus_rings().handle("settings-theme-light", cx);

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
                        .child("点击即改即生效，主窗口、设置窗口及托盘恢复窗口实时同步并持久化。"),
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
                            &fh_dark,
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
                            &fh_light,
                            theme,
                            cx,
                        )),
                ),
        )
        .child(
            render_section_card(theme, "活跃会话导航位置")
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .child("选择活跃会话默认展示在左侧栏还是主区域顶部标签页（进入顶部标签页模式时左侧栏将自动收成快捷栏，随时可展开作为目录）。"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(8.))
                        .children(SessionNavMode::ALL.into_iter().enumerate().map(
                            |(idx, nav_mode)| {
                                let selected = prefs.session_nav_mode == nav_mode;
                                let icon = match nav_mode {
                                    SessionNavMode::Sidebar => IconName::PanelLeft,
                                    SessionNavMode::Tabs => IconName::PanelTop,
                                };
                                div()
                                    .id(("settings-session-nav-mode", idx))
                                    .flex_1()
                                    .min_w(px(210.))
                                    .p(px(10.))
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
                                    .active(|s| s.bg(theme.active))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.select_session_nav_mode(nav_mode, window, cx);
                                    }))
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.))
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
                                                    .child(
                                                        svg()
                                                            .path(icon.path())
                                                            .size(px(14.))
                                                            .text_color(if selected {
                                                                theme.brand
                                                            } else {
                                                                theme.text_muted
                                                            }),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(theme.typo.ui_sm_size))
                                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                                            .text_color(theme.text)
                                                            .child(nav_mode.label()),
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
                                            .child(nav_mode.desc()),
                                    )
                            },
                        )),
                ),
        )
        .child(
            render_section_card(theme, "字号与界面密度")
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .child("调整对话正文、代码块及界面留白密度（全局最小字号不小于 15.0 px），立即刷新主/副双窗并自动持久化。"),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(render_field_label(theme, "正文字号（Markdown 对话阅读）"))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .gap(px(6.))
                                .children(ProseFontSize::ALL.into_iter().enumerate().map(
                                    |(idx, preset)| {
                                        let selected = prefs.prose_size == preset;
                                        render_choice_pill(
                                            ("settings-prose-size", idx),
                                            preset.label(),
                                            selected,
                                            theme,
                                        )
                                        .on_click(cx.listener(
                                            move |this, _, window, cx| {
                                                this.select_prose_font_size(preset, window, cx);
                                            },
                                        ))
                                    },
                                )),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(render_field_label(theme, "代码字号（代码块 / Diff / 命令输出）"))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .gap(px(6.))
                                .children(CodeFontSize::ALL.into_iter().enumerate().map(
                                    |(idx, preset)| {
                                        let selected = prefs.code_size == preset;
                                        render_choice_pill(
                                            ("settings-code-size", idx),
                                            preset.label(),
                                            selected,
                                            theme,
                                        )
                                        .font(theme.fonts.mono_font.clone())
                                        .font_features(theme.tabular_nums())
                                        .on_click(cx.listener(
                                            move |this, _, window, cx| {
                                                this.select_code_font_size(preset, window, cx);
                                            },
                                        ))
                                    },
                                )),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(render_field_label(theme, "界面密度"))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .gap(px(6.))
                                .children(UiDensity::ALL.into_iter().enumerate().map(
                                    |(idx, density)| {
                                        let selected = prefs.density == density;
                                        render_choice_pill(
                                            ("settings-ui-density", idx),
                                            format!("{} · {}", density.label(), density.desc()),
                                            selected,
                                            theme,
                                        )
                                        .on_click(cx.listener(
                                            move |this, _, window, cx| {
                                                this.select_ui_density(density, window, cx);
                                            },
                                        ))
                                    },
                                )),
                        ),
                ),
        )
        .child(humorous_process_copy_card(theme, cx))
        .child(
            render_section_card(theme, "动效与低干扰策略")
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(render_field_label(
                            theme,
                            "减弱动态偏好（同步 gpui_base 全局 reduce_motion）",
                        ))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .gap(px(6.))
                                .children(MotionPreference::ALL.into_iter().enumerate().map(
                                    |(idx, motion)| {
                                        let selected = prefs.motion == motion;
                                        render_choice_pill(
                                            ("settings-motion-pref", idx),
                                            motion.label(),
                                            selected,
                                            theme,
                                        )
                                        .on_click(cx.listener(
                                            move |this, _, window, cx| {
                                                this.select_motion_preference(motion, window, cx);
                                            },
                                        ))
                                    },
                                )),
                        ),
                )
                .child(render_kv_row(
                    theme,
                    "当前生效动效状态",
                    if theme.reduce_motion {
                        "已减弱动态（Reduce Motion = true）"
                    } else {
                        "正常动态（Reduce Motion = false）"
                    },
                    false,
                ))
                .child(render_kv_row(
                    theme,
                    "流式文本动效",
                    "固定关闭逐词淡入（Zero Motion）",
                    false,
                ))
                .child(render_kv_row(
                    theme,
                    "输入光标空闲策略",
                    "5 秒无输入自动停止闪烁",
                    false,
                )),
        )
        .child(
            render_section_card(theme, "当前解析字体栈")
                .child(render_kv_row(
                    theme,
                    "UI 字体",
                    format!(
                        "{} ({:.1} px)",
                        theme.fonts.ui_font.family, theme.typo.ui_size
                    ),
                    false,
                ))
                .child(render_kv_row(
                    theme,
                    "等宽字体",
                    format!(
                        "{} ({:.1} px · tnum)",
                        theme.fonts.mono_font.family, theme.typo.code_size
                    ),
                    true,
                )),
        )
}

fn humorous_process_copy_card(
    theme: &GpuiTheme,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    // The shared section and pill helpers use smaller caption and title sizes.
    let choice = |enabled: bool, label: &'static str| {
        let selected = theme.humorous_process_copy == enabled;
        div()
            .id(("settings-humorous-process-copy", usize::from(enabled)))
            .h(theme.space_control_h)
            .px(px(10.))
            .rounded(theme.r_control)
            .cursor_pointer()
            .bg(if selected { theme.active } else { theme.inset })
            .border_1()
            .border_color(if selected { theme.brand } else { theme.line })
            .hover(|s| s.bg(theme.hover))
            .active(|s| s.bg(theme.active))
            .flex()
            .items_center()
            .text_color(if selected {
                theme.text
            } else {
                theme.text_muted
            })
            .on_click(cx.listener(move |_, _, window, cx| {
                crate::theme::set_humorous_process_copy(enabled, cx);
                window.refresh();
                cx.notify();
            }))
            .child(label)
    };

    div()
        .w_full()
        .rounded(theme.r_shell)
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line)
        .p(theme.space_card_pad)
        .flex()
        .flex_col()
        .gap(theme.space_row_gap)
        .text_size(px(theme.typo.ui_size))
        .text_color(theme.text)
        .child(
            div()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child("趣味执行文案"),
        )
        .child(
            div()
                .text_color(theme.text_muted)
                .child("工具与思考过程收起时展示 100 条随机趣味文案，关闭后恢复标准统计文案"),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(6.))
                .child(choice(true, "开启"))
                .child(choice(false, "关闭")),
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
    focus_handle: &gpui::FocusHandle,
    theme: &GpuiTheme,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let preview = render_theme_mini_preview(mode, theme);

    crate::theme::with_neutral_focus(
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
            .active(|s| s.bg(theme.active))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.select_theme_mode(mode, window, cx);
            })),
        focus_handle,
        theme,
    )
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(preview)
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

fn render_theme_mini_preview(mode: ThemeMode, theme: &GpuiTheme) -> impl IntoElement {
    let p = ColorPalette::for_mode(mode);
    let bg = Hsla::from(rgb(p.bg));
    let panel = Hsla::from(rgb(p.panel));
    let raised = Hsla::from(rgb(p.raised));
    let line = Hsla::from(rgb(p.line));
    let text = Hsla::from(rgb(p.text));
    let text_muted = Hsla::from(rgb(p.text_muted));
    let brand = Hsla::from(rgb(p.brand));
    let ink = Hsla::from(rgb(p.ink));

    div()
        .w_full()
        .h(px(64.))
        .p(px(6.))
        .rounded(theme.r_control)
        .bg(bg)
        .border_1()
        .border_color(line)
        .flex()
        .flex_row()
        .gap(px(5.))
        .child(
            div()
                .w(px(36.))
                .h_full()
                .rounded(theme.r_chip)
                .bg(raised)
                .border_1()
                .border_color(line)
                .p(px(4.))
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(div().w(px(18.)).h(px(4.)).rounded(px(2.)).bg(brand))
                .child(div().w_full().h(px(3.)).rounded(px(2.)).bg(text_muted.opacity(0.45)))
                .child(div().w(px(20.)).h(px(3.)).rounded(px(2.)).bg(text_muted.opacity(0.3))),
        )
        .child(
            div()
                .flex_1()
                .h_full()
                .rounded(theme.r_chip)
                .bg(panel)
                .border_1()
                .border_color(line)
                .p(px(5.))
                .flex()
                .flex_col()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(div().w(px(56.)).h(px(4.)).rounded(px(2.)).bg(text.opacity(0.85)))
                        .child(div().w(px(82.)).h(px(3.)).rounded(px(2.)).bg(text_muted.opacity(0.45))),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .justify_end()
                        .child(div().w(px(20.)).h(px(6.)).rounded(px(3.)).bg(ink)),
                ),
        )
}
