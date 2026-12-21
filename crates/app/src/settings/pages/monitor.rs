use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder as _, px, svg,
};
use gpui_kit_assets::IconName;
use workbench_core::lifecycle::{ProcessReclaimReport, ReclaimPhase};
use workbench_core::model::{HarnessKind, MemoryReadings};
use workbench_core::theme::SignalPriority;

use crate::settings::SettingsWindow;
use crate::theme::GpuiTheme;

use super::render_section_card;

pub fn render_page(
    theme: &GpuiTheme,
    window_view: &SettingsWindow,
    _window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let snap = window_view.snapshot();
    let readings = &snap.memory_readings;
    let live_enabled = window_view.monitor_live_enabled();
    let last_sampled = window_view
        .last_memory_sampled_at()
        .unwrap_or("待采样");

    let live_sig = theme.signal(if live_enabled {
        SignalPriority::Running
    } else {
        SignalPriority::Idle
    });

    let mut reclaim_card = render_section_card(theme, "各引擎存活进程与空闲回收门禁")
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_muted)
                .child("展示 Codex / Pi / agy 当前托管进程树状态、冷恢复耗时与真实安全门禁阻断原因。"),
        );

    for harness in [HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy] {
        reclaim_card = reclaim_card.child(render_engine_reclaim_row(
            theme,
            harness,
            snap.process_reclaim.get(&harness),
            cx,
        ));
    }

    div()
        .flex()
        .flex_col()
        .gap(px(14.))
        .child(
            render_section_card(theme, "采样模式与进程树遥测（零后台空转）")
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.))
                                .min_w(px(0.))
                                .child(
                                    div()
                                        .w(px(7.))
                                        .h(px(7.))
                                        .rounded_full()
                                        .bg(live_sig.dot)
                                        .flex_shrink_0(),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text_muted)
                                        .child(if live_enabled {
                                            "实时刷新已开启（每 5 秒采样；切离本页或关闭设置窗立即停止）"
                                        } else {
                                            "默认手动刷新模式（空闲 0 轮询 / 0 后台重绘）"
                                        }),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .id("settings-refresh-memory")
                                        .px(px(10.))
                                        .h(px(28.))
                                        .rounded(theme.r_control)
                                        .cursor_pointer()
                                        .bg(theme.inset)
                                        .border_1()
                                        .border_color(theme.line_strong)
                                        .hover(|s| s.bg(theme.hover))
                                        .active(|s| s.bg(theme.active))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(5.))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.refresh_memory_telemetry(cx);
                                        }))
                                        .child(
                                            svg()
                                                .path(IconName::RotateCcw.path())
                                                .size(px(11.))
                                                .text_color(theme.text_muted),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.caption_size))
                                                .text_color(theme.text)
                                                .child("立即刷新"),
                                        ),
                                )
                                .child(
                                    div()
                                        .id("settings-toggle-monitor-live")
                                        .px(px(10.))
                                        .h(px(28.))
                                        .rounded(theme.r_control)
                                        .cursor_pointer()
                                        .bg(if live_enabled {
                                            live_sig.bg
                                        } else {
                                            theme.inset
                                        })
                                        .border_1()
                                        .border_color(if live_enabled {
                                            live_sig.border
                                        } else {
                                            theme.line_strong
                                        })
                                        .hover(|s| s.bg(theme.hover))
                                        .active(|s| s.bg(theme.active))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toggle_monitor_live(cx);
                                        }))
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.caption_size))
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(if live_enabled {
                                                    live_sig.ink
                                                } else {
                                                    theme.text
                                                })
                                                .child(if live_enabled {
                                                    "停止实时刷新"
                                                } else {
                                                    "实时刷新"
                                                }),
                                        ),
                                ),
                        ),
                )
                .child(
                    div()
                        .grid()
                        .grid_cols(2)
                        .gap(px(8.))
                        .child(render_tnum_metric_tile(
                            theme,
                            IconName::MemoryStick,
                            "薛定谔的魔盒私有工作集",
                            MemoryReadings::format_mib(readings.app_private_ws_kib),
                            if cfg!(target_os = "linux") {
                                "workbench · RssAnon"
                            } else {
                                "app.exe Private Working Set"
                            },
                        ))
                        .child(render_tnum_metric_tile(
                            theme,
                            IconName::Cpu,
                            "托管进程总计",
                            format!(
                                "{} 进程 · {}",
                                readings.active_harness_processes,
                                if readings.active_harness_processes > 0 {
                                    MemoryReadings::format_mib(readings.harness_private_ws_kib)
                                } else {
                                    "0.0 MiB".to_string()
                                }
                            ),
                            readings.harness_subtitle(),
                        ))
                        .child(render_tnum_metric_tile(
                            theme,
                            IconName::Activity,
                            "进程树峰值 (Peak)",
                            MemoryReadings::format_mib(readings.tree_peak_kib),
                            format!(
                                "整树当前 {}",
                                MemoryReadings::format_mib(readings.tree_current_kib)
                            ),
                        ))
                        .child(render_tnum_metric_tile(
                            theme,
                            IconName::Info,
                            "上次采样时间",
                            last_sampled.to_string(),
                            if live_enabled {
                                "每 5 秒自动更新"
                            } else {
                                "按需手动采样"
                            },
                        )),
                ),
        )
        .child(reclaim_card)
}

fn render_tnum_metric_tile(
    theme: &GpuiTheme,
    icon: IconName,
    label: &'static str,
    value: impl Into<SharedString>,
    subtitle: impl Into<SharedString>,
) -> impl IntoElement {
    div()
        .p(px(10.))
        .rounded(theme.r_control)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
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
                        .child(label),
                ),
        )
        .child(
            div()
                .font(theme.fonts.mono_font.clone())
                .font_features(theme.tabular_nums())
                .text_size(px(15.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .truncate()
                .child(value.into()),
        )
        .child(
            div()
                .font(theme.fonts.mono_font.clone())
                .font_features(theme.tabular_nums())
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_muted)
                .truncate()
                .child(subtitle.into()),
        )
}

fn render_engine_reclaim_row(
    theme: &GpuiTheme,
    harness: HarnessKind,
    report: Option<&ProcessReclaimReport>,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let default_report;
    let rep = match report {
        Some(r) => r,
        None => {
            default_report = ProcessReclaimReport {
                harness,
                message: "尚未触发或无常驻进程（按需懒启动）".to_string(),
                ..ProcessReclaimReport::default_for_harness(harness)
            };
            &default_report
        }
    };

    let priority = match rep.phase {
        ReclaimPhase::Idle => {
            if rep.process_running {
                SignalPriority::Running
            } else {
                SignalPriority::Idle
            }
        }
        ReclaimPhase::Reclaiming => SignalPriority::Pending,
        ReclaimPhase::Reclaimed => SignalPriority::Success,
        ReclaimPhase::Blocked => SignalPriority::Pending,
        ReclaimPhase::Failed => SignalPriority::Error,
    };
    let sig = theme.signal(priority);
    let is_reclaiming = rep.phase == ReclaimPhase::Reclaiming;
    let key = harness.code();

    let status_text = if rep.process_running {
        format!("存活 · {}", rep.phase.label())
    } else {
        rep.phase.label().to_string()
    };

    let stats_line = format!(
        "子进程 {} · 队列 {}{}",
        rep.alive_child_processes,
        rep.queued_prompts,
        rep.last_resume_latency_ms
            .map(|ms| format!(" · 上次冷恢复 {ms} ms"))
            .unwrap_or_default()
    );

    div()
        .p(px(10.))
        .rounded(theme.r_control)
        .bg(theme.inset)
        .border_1()
        .border_color(if !rep.blockers.is_empty() {
            sig.border
        } else {
            theme.line
        })
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(7.))
                        .child(
                            div()
                                .w(px(7.))
                                .h(px(7.))
                                .rounded_full()
                                .bg(sig.dot)
                                .flex_shrink_0(),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child(harness.label()),
                        )
                        .child(
                            div()
                                .px(px(6.))
                                .h(px(24.))
                                .rounded(theme.r_chip)
                                .bg(sig.bg)
                                .flex()
                                .items_center()
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(sig.ink)
                                        .child(status_text),
                                ),
                        ),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("settings-reclaim-{key}")))
                        .h(px(28.))
                        .px(px(10.))
                        .rounded(theme.r_control)
                        .bg(if is_reclaiming {
                            theme.inset
                        } else {
                            theme.panel
                        })
                        .border_1()
                        .border_color(if is_reclaiming {
                            theme.line
                        } else {
                            theme.line_strong
                        })
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .flex_shrink_0()
                        .when(!is_reclaiming, |btn| {
                            btn.cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.reclaim_idle_process(harness, cx);
                                }))
                        })
                        .child(
                            svg()
                                .path(IconName::RotateCcw.path())
                                .size(px(11.))
                                .text_color(if is_reclaiming {
                                    theme.text_ghost
                                } else {
                                    theme.text_muted
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(if is_reclaiming {
                                    theme.text_ghost
                                } else {
                                    theme.text
                                })
                                .child(if is_reclaiming {
                                    "回收中…"
                                } else {
                                    "回收空闲进程"
                                }),
                        ),
                ),
        )
        .child(
            div()
                .font(theme.fonts.mono_font.clone())
                .font_features(theme.tabular_nums())
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_muted)
                .child(stats_line),
        )
        .when(!rep.message.is_empty(), |col| {
            col.child(
                div()
                    .text_size(px(theme.typo.caption_size))
                    .text_color(theme.text_faint)
                    .child(rep.message.clone()),
            )
        })
        .when(!rep.blockers.is_empty(), |col| {
            let blocker_sig = theme.signal(SignalPriority::Pending);
            col.child(
                div()
                    .p(px(8.))
                    .rounded(theme.r_control)
                    .bg(blocker_sig.bg)
                    .border_1()
                    .border_color(blocker_sig.border)
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .font_features(theme.tabular_nums())
                            .text_size(px(theme.typo.caption_size))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(blocker_sig.ink)
                            .child(format!("门禁阻断原因（{} 项）：", rep.blockers.len())),
                    )
                    .children(rep.blockers.iter().map(|b| {
                        div()
                            .text_size(px(theme.typo.caption_size))
                            .text_color(blocker_sig.ink)
                            .child(format!("• [{}] {}", b.thread_title, b.detail))
                    })),
            )
        })
}
