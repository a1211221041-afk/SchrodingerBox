use gpui::{
    Context, Hsla, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder as _, px, rgb, svg,
};
use gpui_component::input::Input;
use gpui_kit_assets::IconName;
use workbench_core::theme::{ColorPalette, SignalPriority, ThemeMode};

use crate::settings::SettingsWindow;
use crate::settings::updater::{
    AppUpdateStatus, current_app_version, download_issue, summarize_release_notes,
    trigger_update_check, trigger_update_download_and_install, update_status,
};
use crate::theme::{
    CODE_FONT_SIZE_MAX_PX, CODE_FONT_SIZE_MIN_PX, CodeFontSize, GpuiTheme, MotionPreference,
    PROSE_FONT_SIZE_MAX_PX, PROSE_FONT_SIZE_MIN_PX, ProseFontSize, SessionNavMode, UiDensity,
    current_ui_preferences, format_font_size_px,
};

use super::{
    render_choice_pill, render_hairline_panel, render_inspector_row, render_inspector_section,
    render_kv_row, render_segmented_tray,
};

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
    let active_prose_px = prefs.effective_prose_size_px();
    let active_code_px = prefs.effective_code_size_px();
    let prose_error = window_view.prose_font_error();
    let code_error = window_view.code_font_error();
    let err_sig = theme.signal(SignalPriority::Error);

    div()
        .flex()
        .flex_col()
        .gap(px(20.))
        .child(software_update_section(theme, cx))
        .child(
            render_inspector_section(
                theme,
                "主题与导航",
                Some("主窗口、设置窗口与托盘恢复窗口实时同步并持久化"),
            )
            .child(
                div()
                    .py(px(12.))
                    .border_b_1()
                    .border_color(theme.line)
                    .flex()
                    .flex_row()
                    .gap(px(10.))
                    .child(theme_option_card(
                        "settings-theme-dark",
                        ThemeMode::Dark,
                        "深色 (Graphite Dark)",
                        "低眩光深灰纸面与温暖琥珀焦点",
                        IconName::Moon,
                        current_mode == ThemeMode::Dark,
                        &fh_dark,
                        theme,
                        cx,
                    ))
                    .child(theme_option_card(
                        "settings-theme-light",
                        ThemeMode::Light,
                        "浅色 (Plaster Light)",
                        "温和哑光浅灰纸面与清晰细分隔线",
                        IconName::Sun,
                        current_mode == ThemeMode::Light,
                        &fh_light,
                        theme,
                        cx,
                    )),
            )
            .child(render_inspector_row(
                theme,
                "活跃会话导航位置",
                Some("会话列表默认显示在左侧栏或主区域顶部标签页".into()),
                render_segmented_tray(theme).children(
                    SessionNavMode::ALL.into_iter().enumerate().map(|(idx, nav_mode)| {
                        render_choice_pill(
                            ("settings-session-nav-mode", idx),
                            nav_mode.label(),
                            prefs.session_nav_mode == nav_mode,
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.select_session_nav_mode(nav_mode, window, cx);
                        }))
                    }),
                ),
                true,
            )),
        )
        .child(
            render_inspector_section(
                theme,
                "字号与排版",
                Some("支持直接输入数值、步进微调与快捷预设，改数字即时同步下方实时预览"),
            )
            .child(render_inspector_row(
                theme,
                "正文字号（Markdown 阅读）",
                Some(SharedString::from(format!(
                    "合法区间 {:.0}–{:.0} px · 当前 {} px",
                    PROSE_FONT_SIZE_MIN_PX,
                    PROSE_FONT_SIZE_MAX_PX,
                    format_font_size_px(active_prose_px)
                ))),
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.))
                            .child(render_font_numeric_control(
                                "settings-prose",
                                window_view.prose_font_input(),
                                prose_error.is_some(),
                                theme,
                                cx.listener(|this, _, window, cx| {
                                    this.step_prose_font_size(-0.5, window, cx);
                                }),
                                cx.listener(|this, _, window, cx| {
                                    this.step_prose_font_size(0.5, window, cx);
                                }),
                            ))
                            .child(render_segmented_tray(theme).children(
                                ProseFontSize::ALL.into_iter().enumerate().map(|(idx, preset)| {
                                    let selected = (active_prose_px - preset.px_size()).abs() < 0.05
                                        && (prefs.prose_size_px_x10.is_some()
                                            || prefs.prose_size == preset);
                                    render_choice_pill(
                                        ("settings-prose-size", idx),
                                        preset.label(),
                                        selected,
                                        theme,
                                    )
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.select_prose_font_size(preset, window, cx);
                                    }))
                                }),
                            )),
                    )
                    .when_some(prose_error, |col, err| {
                        col.child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(err_sig.ink)
                                .child(err.to_string()),
                        )
                    }),
                false,
            ))
            .child(render_inspector_row(
                theme,
                "代码字号（代码块 / Diff / 输出）",
                Some(SharedString::from(format!(
                    "合法区间 {:.0}–{:.0} px · 当前 {} px（等宽 tnum）",
                    CODE_FONT_SIZE_MIN_PX,
                    CODE_FONT_SIZE_MAX_PX,
                    format_font_size_px(active_code_px)
                ))),
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.))
                            .child(render_font_numeric_control(
                                "settings-code",
                                window_view.code_font_input(),
                                code_error.is_some(),
                                theme,
                                cx.listener(|this, _, window, cx| {
                                    this.step_code_font_size(-0.5, window, cx);
                                }),
                                cx.listener(|this, _, window, cx| {
                                    this.step_code_font_size(0.5, window, cx);
                                }),
                            ))
                            .child(render_segmented_tray(theme).children(
                                CodeFontSize::ALL.into_iter().enumerate().map(|(idx, preset)| {
                                    let selected = (active_code_px - preset.px_size()).abs() < 0.05
                                        && (prefs.code_size_px_x10.is_some()
                                            || prefs.code_size == preset);
                                    render_choice_pill(
                                        ("settings-code-size", idx),
                                        preset.label(),
                                        selected,
                                        theme,
                                    )
                                    .font(theme.fonts.mono_font.clone())
                                    .font_features(theme.tabular_nums())
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.select_code_font_size(preset, window, cx);
                                    }))
                                }),
                            )),
                    )
                    .when_some(code_error, |col, err| {
                        col.child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(err_sig.ink)
                                .child(err.to_string()),
                        )
                    }),
                false,
            ))
            .child(render_inspector_row(
                theme,
                "界面密度",
                Some("紧凑适合小屏，舒适适合长时阅读".into()),
                render_segmented_tray(theme).children(UiDensity::ALL.into_iter().enumerate().map(
                    |(idx, density)| {
                        render_choice_pill(
                            ("settings-ui-density", idx),
                            density.label(),
                            prefs.density == density,
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.select_ui_density(density, window, cx);
                        }))
                    },
                )),
                false,
            ))
            .child(
                div()
                    .pt(px(12.))
                    .child(render_typography_live_preview(theme)),
            ),
        )
        .child(
            render_inspector_section(
                theme,
                "动效与文案",
                Some("同步 gpui_base 全局 reduce_motion 与低干扰交互策略"),
            )
            .child(render_inspector_row(
                theme,
                "趣味执行文案",
                Some("工具与思考过程收起时展示 174 条随机趣味文案，关闭后恢复标准统计".into()),
                boolean_choices(
                    "settings-humorous-process-copy",
                    theme.humorous_process_copy,
                    crate::theme::set_humorous_process_copy,
                    theme,
                    cx,
                ),
                false,
            ))
            .child(render_inspector_row(
                theme,
                "减弱动态偏好",
                Some(SharedString::from(if theme.reduce_motion {
                    "当前生效：已减弱动态（Reduce Motion = true）"
                } else {
                    "当前生效：正常动态（Reduce Motion = false）"
                })),
                render_segmented_tray(theme).children(
                    MotionPreference::ALL.into_iter().enumerate().map(|(idx, motion)| {
                        render_choice_pill(
                            ("settings-motion-pref", idx),
                            motion.label(),
                            prefs.motion == motion,
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.select_motion_preference(motion, window, cx);
                        }))
                    }),
                ),
                false,
            ))
            .child(render_kv_row(
                theme,
                "流式文本动效 / 光标空闲策略",
                "逐词淡入固定关闭 · 5 秒无输入自动停止闪烁",
                false,
            ))
            .child(render_kv_row(
                theme,
                "当前解析字体栈",
                format!(
                    "UI: {} ({:.1} px) · Mono: {} ({:.1} px · tnum)",
                    theme.fonts.ui_font.family,
                    theme.typo.prose_size,
                    theme.fonts.mono_font.family,
                    theme.typo.code_size
                ),
                true,
            )),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_font_numeric_control(
    id_prefix: &'static str,
    input: &gpui::Entity<gpui_component::input::InputState>,
    has_error: bool,
    theme: &GpuiTheme,
    on_dec: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
    on_inc: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    let err_sig = theme.signal(SignalPriority::Error);
    let step_btn = |suffix: &'static str, glyph: &'static str| {
        div()
            .id(SharedString::from(format!("{id_prefix}-{suffix}")))
            .w(px(28.))
            .h(theme.space_control_h)
            .rounded(theme.r_chip)
            .bg(theme.inset)
            .border_1()
            .border_color(theme.line)
            .cursor_pointer()
            .hover(|s| s.bg(theme.hover))
            .active(|s| s.bg(theme.active))
            .flex()
            .items_center()
            .justify_center()
            .font(theme.fonts.mono_font.clone())
            .text_size(px(theme.typo.ui_sm_size))
            .text_color(theme.text)
            .child(glyph)
    };

    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.))
        .child(step_btn("dec", "−").on_click(on_dec))
        .child(
            div()
                .w(px(72.))
                .rounded(theme.r_control)
                .when(has_error, |wrap| {
                    wrap.border_1().border_color(err_sig.dot).bg(err_sig.bg)
                })
                .child(Input::new(input).text_size(px(theme.typo.ui_size))),
        )
        .child(step_btn("inc", "+").on_click(on_inc))
        .child(
            div()
                .font(theme.fonts.mono_font.clone())
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_faint)
                .child("px"),
        )
}

/// Real-time typography preview pane rendered directly with active `prose_size` and `code_size` (`WO-118`).
fn render_typography_live_preview(theme: &GpuiTheme) -> impl IntoElement {
    let prose_px = theme.typo.prose_size;
    let prose_lh = theme.typo.prose_line_height_dip();
    let code_px = theme.typo.code_size;
    let code_lh = theme.typo.code_line_height;

    render_hairline_panel(theme)
        .id("settings-typography-live-preview")
        .bg(theme.panel)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .pb(px(6.))
                .border_b_1()
                .border_color(theme.line)
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .text_size(theme.fonts.micro_label())
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.brand)
                        .child("实时排版预览 · LIVE PREVIEW"),
                )
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .font_features(theme.tabular_nums())
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .child(format!(
                            "正文 {} px · 代码 {} px",
                            format_font_size_px(prose_px),
                            format_font_size_px(code_px)
                        )),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
                        .text_size(px((prose_px * 1.15).max(prose_px)))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child("精密工作台 · Typography Live Preview"),
                )
                .child(
                    div()
                        .text_size(px(prose_px))
                        .line_height(px(prose_lh))
                        .text_color(theme.text)
                        .child("中文与 English Markdown 混排实时预览：修改上方正文字号或代码字号数值时，行高、字重对比与代码块密度将即时同步变化。"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(px(prose_px))
                                .line_height(px(prose_lh))
                                .text_color(theme.text_muted)
                                .child("行内代码参照："),
                        )
                        .child(
                            div()
                                .px(px(6.))
                                .py(px(1.))
                                .rounded(theme.r_chip)
                                .bg(theme.accent)
                                .font(theme.fonts.mono_font.clone())
                                .text_size(px(code_px))
                                .text_color(theme.accent_fg)
                                .child("worktree_policy = \"forbid\""),
                        ),
                ),
        )
        .child(
            div()
                .w_full()
                .rounded(theme.r_control)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line)
                .p(px(10.))
                .font(theme.fonts.mono_font.clone())
                .font_features(theme.tabular_nums())
                .text_size(px(code_px))
                .line_height(px(code_lh))
                .text_color(theme.text)
                .flex()
                .flex_col()
                .gap(px(2.))
                .child("fn estimate_quota(used_pct: f64, spent_usd: f64) -> Option<f64> {")
                .child("    (used_pct >= 1.0 && spent_usd >= 0.01).then(|| spent_usd / (used_pct / 100.0))")
                .child("}"),
        )
}

fn software_update_section(theme: &GpuiTheme, cx: &Context<SettingsWindow>) -> gpui::Div {
    let status = update_status(cx);
    let mut banner = render_hairline_panel(theme).bg(theme.panel);
    let detail_color = theme.text_muted;
    let mut download = None;

    let status_badge_text: Option<String> = match status {
        AppUpdateStatus::Idle => None,
        AppUpdateStatus::Checking => Some("正在检查更新…".to_string()),
        AppUpdateStatus::UpToDate { latest } => Some(format!("已是最新 ({latest})")),
        AppUpdateStatus::Available { release } => {
            if download_issue(release).is_none() {
                download = Some(release);
            }
            Some(format!("发现新版本 {}", release.tag_name))
        }
        AppUpdateStatus::Downloading { release } => {
            Some(format!("下载中 {} (SHA-256)", release.tag_name))
        }
        AppUpdateStatus::Installing { release } => {
            Some(format!("正在安装 {}", release.tag_name))
        }
        AppUpdateStatus::ReadyToOpen { release, .. } => {
            Some(format!("{} 已校验就绪", release.tag_name))
        }
        AppUpdateStatus::Failed { retry_release, .. } => {
            download = retry_release.as_ref();
            Some("更新失败".to_string())
        }
    };

    let checking = matches!(status, AppUpdateStatus::Checking);
    let busy = matches!(
        status,
        AppUpdateStatus::Checking
            | AppUpdateStatus::Downloading { .. }
            | AppUpdateStatus::Installing { .. }
    );

    let action_btn = |id: &'static str, label: &'static str, primary: bool| {
        div()
            .id(id)
            .h(theme.space_control_h)
            .px(px(12.))
            .rounded(theme.r_control)
            .flex()
            .items_center()
            .text_size(px(theme.typo.caption_size))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .when(primary, |b| b.bg(theme.brand).text_color(theme.brand_fg))
            .when(!primary, |b| {
                b.bg(theme.inset)
                    .border_1()
                    .border_color(theme.line_strong)
                    .text_color(if busy { theme.text_faint } else { theme.text })
            })
            .when(!busy, |b| b.cursor_pointer().hover(|s| s.opacity(0.9)))
            .child(label)
    };

    banner = banner.child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .flex_wrap()
            .gap(px(12.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.))
                    .child(
                        div()
                            .font(theme.fonts.mono_font.clone())
                            .font_features(theme.tabular_nums())
                            .text_size(px(theme.typo.ui_size))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child(current_app_version()),
                    )
                    .when_some(status_badge_text, |row, badge| {
                        let is_err = matches!(status, AppUpdateStatus::Failed { .. });
                        let is_ok = matches!(
                            status,
                            AppUpdateStatus::UpToDate { .. }
                                | AppUpdateStatus::ReadyToOpen { .. }
                        );
                        let sig = if is_err {
                            theme.signal(SignalPriority::Error)
                        } else if is_ok {
                            theme.signal(SignalPriority::Success)
                        } else {
                            theme.signal(SignalPriority::Pending)
                        };
                        row.child(
                            div()
                                .px(px(8.))
                                .h(px(22.))
                                .rounded_full()
                                .bg(sig.bg)
                                .border_1()
                                .border_color(sig.border)
                                .flex()
                                .items_center()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(sig.ink)
                                .child(badge),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .when(download.is_some(), |row| {
                        let label = if matches!(status, AppUpdateStatus::Failed { .. }) {
                            "重试下载并更新"
                        } else {
                            "下载并更新"
                        };
                        row.child(
                            action_btn("settings-download-update", label, true)
                                .on_click(|_, _, cx| trigger_update_download_and_install(cx)),
                        )
                    })
                    .child(
                        action_btn(
                            "settings-check-update",
                            if checking {
                                "正在检查更新…"
                            } else {
                                "检查更新"
                            },
                            false,
                        )
                        .when(!busy, |b| {
                            b.on_click(|_, _, cx| trigger_update_check(false, cx))
                        }),
                    ),
            ),
    );

    match status {
        AppUpdateStatus::Available { release } => {
            let notes = summarize_release_notes(&release.body, 3);
            if !notes.is_empty() {
                banner = banner.child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(detail_color)
                        .child(notes),
                );
            }
            if let Some(issue) = download_issue(release) {
                banner = banner.child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(detail_color)
                        .child(issue),
                );
            }
        }
        AppUpdateStatus::ReadyToOpen {
            release,
            file_path,
            instruction,
        } => {
            banner = banner.child(
                div()
                    .text_size(px(theme.typo.caption_size))
                    .text_color(detail_color)
                    .child(format!(
                        "{} 已下载并通过校验。{} · {}",
                        release.tag_name,
                        instruction,
                        file_path.display()
                    )),
            );
        }
        AppUpdateStatus::Failed { message, .. } => {
            banner = banner.child(
                div()
                    .text_size(px(theme.typo.caption_size))
                    .text_color(theme.bad)
                    .child(summarize_release_notes(message, 2)),
            );
        }
        _ => {}
    }

    render_inspector_section(
        theme,
        "软件更新",
        Some("GitHub Releases · SHA-256 校验后自动重启升级"),
    )
    .child(div().pt(px(10.)).child(banner))
    .child(render_inspector_row(
        theme,
        "启动时自动检查更新",
        Some("仅检查是否有新版本，未经确认不会自动下载".into()),
        boolean_choices(
            "settings-auto-check-updates",
            theme.auto_check_updates,
            crate::theme::set_auto_check_updates,
            theme,
            cx,
        ),
        true,
    ))
}

fn boolean_choices(
    id: &'static str,
    current: bool,
    set: fn(bool, &mut gpui::App),
    theme: &GpuiTheme,
    cx: &Context<SettingsWindow>,
) -> gpui::Div {
    let choice = |enabled: bool, label: &'static str| {
        let selected = current == enabled;
        render_choice_pill((id, usize::from(enabled)), label, selected, theme).on_click(
            cx.listener(move |_, _, window, cx| {
                set(enabled, cx);
                window.refresh();
                cx.notify();
            }),
        )
    };

    render_segmented_tray(theme)
        .child(choice(true, "开启"))
        .child(choice(false, "关闭"))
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
        .h(px(58.))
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
                .child(
                    div()
                        .w_full()
                        .h(px(3.))
                        .rounded(px(2.))
                        .bg(text_muted.opacity(0.45)),
                )
                .child(
                    div()
                        .w(px(20.))
                        .h(px(3.))
                        .rounded(px(2.))
                        .bg(text_muted.opacity(0.3)),
                ),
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
                        .child(
                            div()
                                .w(px(56.))
                                .h(px(4.))
                                .rounded(px(2.))
                                .bg(text.opacity(0.85)),
                        )
                        .child(
                            div()
                                .w(px(82.))
                                .h(px(3.))
                                .rounded(px(2.))
                                .bg(text_muted.opacity(0.45)),
                        ),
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
