use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement, Styled,
    Window, div, px,
};
use workbench_core::model::{HarnessKind, MemoryReadings};

use crate::settings::SettingsWindow;
use crate::theme::GpuiTheme;

use super::{render_kv_row, render_section_card};

pub fn render_page(
    theme: &GpuiTheme,
    window_view: &SettingsWindow,
    _window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let snap = window_view.snapshot();
    let readings = &snap.memory_readings;

    let mut reclaim_card = render_section_card(theme, "Harness 空闲回收状态");
    for harness in [HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy] {
        let summary = match snap.process_reclaim.get(&harness) {
            Some(report) => format!(
                "{:?} · {} 进程 · {}",
                report.phase, report.alive_child_processes, report.message
            ),
            None => "待机 · 0 进程".to_string(),
        };
        reclaim_card = reclaim_card.child(render_kv_row(theme, harness.label(), summary, true));
    }

    div()
        .flex()
        .flex_col()
        .gap(px(14.))
        .child(
            render_section_card(theme, "Windows 进程树内存遥测")
                .child(render_kv_row(
                    theme,
                    "app.exe 私有工作集",
                    MemoryReadings::format_mib(readings.app_private_ws_kib),
                    true,
                ))
                .child(render_kv_row(
                    theme,
                    "Harness 进程树",
                    readings.harness_headline(),
                    true,
                ))
                .child(render_kv_row(
                    theme,
                    "整树当前 / 峰值",
                    format!(
                        "{} / {} · {} 子进程",
                        MemoryReadings::format_mib(readings.tree_current_kib),
                        MemoryReadings::format_mib(readings.tree_peak_kib),
                        readings.active_harness_processes
                    ),
                    true,
                ))
                .child(
                    div()
                        .pt(px(4.))
                        .flex()
                        .flex_row()
                        .justify_end()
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
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.refresh_memory_telemetry(cx);
                                }))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text)
                                        .child("立即采样"),
                                ),
                        ),
                ),
        )
        .child(reclaim_card)
        .child(
            render_section_card(theme, "阶段 3 扩展边界")
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .child("实时轮询开关（仅监控页打开时激活）与各 Harness 回收操作将在阶段 3（WO-069）接入本页。"),
                ),
        )
}
