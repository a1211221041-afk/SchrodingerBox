use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement, Styled,
    Window, div, prelude::FluentBuilder as _, px, svg,
};
use gpui_kit_assets::IconName;
use workbench_core::command::{UiCommand, WatchdogConfig, WatchdogJudgeConfig};
use workbench_core::model::HarnessKind;
use workbench_core::theme::SignalPriority;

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
    let err_sig = theme.signal(SignalPriority::Error);
    let fh_quit = window_view
        .focus_rings()
        .handle("settings-explicit-quit-app", cx);

    div()
        .flex()
        .flex_col()
        .gap(px(14.))
        .when(!cfg!(windows), |page| {
            page.child(render_section_card(theme, "主窗口关闭策略").child(
                div()
                    .text_size(px(theme.typo.caption_size))
                    .text_color(theme.text_muted)
                    .child("当前平台没有系统托盘。关闭主窗口会保存草稿、停止受管进程并退出应用。"),
            ))
        })
        .when(cfg!(windows), |page| page.child(
            render_section_card(theme, "主窗口关闭策略")
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .child("选择关闭主窗口时的应用生命周期策略，立即同步主窗 ClosePolicy、Windows 系统托盘图标并持久化至 SQLite。"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(10.))
                        .child(close_policy_card(
                            "settings-bg-mode-desktop",
                            false,
                            !bg_enabled,
                            "关闭主窗即退出应用",
                            "DesktopCoupled · 退出时立即结束托盘与全部受管 Harness 子进程，零后台常驻。",
                            IconName::WindowClose,
                            theme,
                            cx,
                        ))
                        .child(close_policy_card(
                            "settings-bg-mode-tray",
                            true,
                            bg_enabled,
                            "后台托管保留托盘与 Core",
                            "BackgroundHost · 隐藏至系统托盘，保持 CoreRuntime、后台观察与远程服务在线。",
                            IconName::Layers,
                            theme,
                            cx,
                        )),
                )
                .child(render_kv_row(
                    theme,
                    "当前持久化策略",
                    if bg_enabled {
                        "BackgroundHost（后台托盘常驻）"
                    } else {
                        "DesktopCoupled（关窗即完全退出）"
                    },
                    false,
                )),
        )
        .child(
            render_section_card(theme, "双窗关闭与托盘交互语义")
                .child(render_kv_row(
                    theme,
                    "仅关闭设置窗口",
                    "仅销毁当前设置窗口并停止运行监控轮询，不影响主窗口或后台任务",
                    false,
                ))
                .child(render_kv_row(
                    theme,
                    "关闭主窗口时设置窗行为",
                    "自动刷盘主窗输入草稿并一并关闭设置窗，绝不遗留孤儿设置窗",
                    false,
                ))
                .child(render_kv_row(
                    theme,
                    "托盘恢复主窗（后台模式）",
                    "双击托盘图标或点击「打开薛定谔的魔盒」随时重建主窗口并恢复上次活动会话",
                    false,
                ))
                .child(render_kv_row(
                    theme,
                    "托盘右键快捷菜单",
                    "「打开薛定谔的魔盒」 / 「切换后台模式」 / 「彻底退出」",
                    false,
                )),
        ))
        .child(watchdog_card(theme, cx))
        .child(
            render_section_card(theme, "进程退出控制")
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(12.))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .child("立即彻底退出薛定谔的魔盒"),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text_muted)
                                        .child(if cfg!(windows) {
                                            "刷盘草稿、撤销系统托盘图标、关闭双窗并终止全部受管子进程。"
                                        } else {
                                            "保存草稿、关闭双窗并终止全部受管子进程。"
                                        }),
                                ),
                        )
                        .child(
                            crate::theme::with_neutral_focus(
                                div()
                                    .id("settings-explicit-quit-app")
                                    .min_w(px(crate::theme::MIN_DANGEROUS_HIT_SIZE))
                                    .px(px(12.))
                                    .h(px(30.))
                                    .rounded(theme.r_control)
                                    .cursor_pointer()
                                    .bg(err_sig.bg)
                                    .border_1()
                                    .border_color(err_sig.border)
                                    .hover(move |s| s.bg(err_sig.dot.opacity(0.22)))
                                    .active(|s| s.bg(theme.press_danger_bg()))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .flex_shrink_0()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.request_explicit_quit(cx);
                                    }))
                                    .child(
                                        div()
                                            .text_size(px(theme.typo.caption_size))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(err_sig.ink)
                                            .child("彻底退出"),
                                    ),
                                &fh_quit,
                                theme,
                            ),
                        ),
                ),
        )
}

fn watchdog_card(theme: &GpuiTheme, cx: &Context<SettingsWindow>) -> gpui::Div {
    let current = crate::theme::current_ui_preferences(cx).watchdog_config();
    let choice = |id: &'static str, label: &'static str, config: WatchdogConfig| {
        let selected = config == current;
        div()
            .id(id)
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
            .on_click(cx.listener(move |this, _, _, cx| {
                if crate::theme::set_watchdog_prefs(&config, cx) {
                    if !crate::dispatch_settings_command(
                        UiCommand::SetWatchdogConfig {
                            config: config.clone(),
                        },
                        cx,
                    ) {
                        this.show_toast(
                            crate::theme::ToastTone::Warning,
                            "看门狗配置未能发送到 Core，当前巡检策略未更新。",
                            cx,
                        );
                    }
                    cx.notify();
                }
            }))
            .child(label)
    };
    let row = || div().flex().flex_wrap().items_center().gap(px(6.));
    let mut timeouts = row();
    for (id, label, timeout_secs) in [
        ("watchdog-off", "关闭", None),
        ("watchdog-60", "1 分钟", Some(60)),
        ("watchdog-180", "3 分钟", Some(180)),
        ("watchdog-300", "5 分钟", Some(300)),
        ("watchdog-600", "10 分钟", Some(600)),
        ("watchdog-900", "15 分钟", Some(900)),
    ] {
        let mut config = current.clone();
        config.timeout_secs = timeout_secs;
        timeouts = timeouts.child(choice(id, label, config));
    }
    let mut judges = row();
    for (id, label, preset) in [
        ("watchdog-program", "仅程序 30s 观察（推荐）", None),
        (
            "watchdog-codex",
            "GPT-5.4 mini",
            Some((HarnessKind::Codex, "gpt-5.4-mini")),
        ),
        (
            "watchdog-agy",
            "Gemini 3.7 Flash",
            Some((HarnessKind::Agy, "gemini-3.7-flash")),
        ),
    ] {
        let mut config = current.clone();
        config.judge = preset.map(|(harness, model)| WatchdogJudgeConfig {
            harness,
            model_id: Some(model.to_owned()),
        });
        judges = judges.child(choice(id, label, config));
    }
    let mut wake = row().child("主会话卡死自动唤醒");
    for (id, label, enabled) in [
        ("watchdog-wake-on", "开启", true),
        ("watchdog-wake-off", "关闭", false),
    ] {
        let mut config = current.clone();
        config.auto_wake_parent = enabled;
        wake = wake.child(choice(id, label, config));
    }

    // Keep the card title, labels and choices at the full UI text size.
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
                .child("会话卡死巡检（看门狗 2.0）"),
        )
        .child("巡检超时阈值")
        .child(timeouts)
        .child(div().text_color(theme.text_muted).child(
            "触发后会先持续观察 30 秒，有新活动自动取消，防止误杀。确认卡死后会自动终止子会话。",
        ))
        .child("二次确认模型（可选）")
        .child(judges)
        .child(
            div()
                .text_color(theme.text_muted)
                .child("模型复核在后台独立执行，不写入主对话流。请确保对应的 Codex 或 agy 可用。"),
        )
        .child(wake)
}

#[allow(clippy::too_many_arguments)]
fn close_policy_card(
    id: &'static str,
    target_enabled: bool,
    selected: bool,
    title: &'static str,
    desc: &'static str,
    icon: IconName,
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
        .active(|s| s.bg(theme.active))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.set_background_host_mode(target_enabled, cx);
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
                .gap(px(6.))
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
