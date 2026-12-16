use gpui::{Context, IntoElement, ParentElement, Styled, Window, div, px};
use workbench_core::model::HarnessKind;

use crate::settings::SettingsWindow;
use crate::theme::GpuiTheme;

use super::{render_kv_row, render_section_card};

pub fn render_page(
    theme: &GpuiTheme,
    window_view: &SettingsWindow,
    _window: &mut Window,
    _cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let snap = window_view.snapshot();

    div()
        .flex()
        .flex_col()
        .gap(px(14.))
        .child(
            render_section_card(theme, "新会话默认引擎与运行时状态")
                .child(render_kv_row(
                    theme,
                    "当前激活引擎",
                    snap.active_harness.label(),
                    false,
                ))
                .child(render_kv_row(
                    theme,
                    "Codex CLI",
                    harness_status_label(snap.process_reclaim.get(&HarnessKind::Codex)),
                    false,
                ))
                .child(render_kv_row(
                    theme,
                    "Pi Agent",
                    harness_status_label(snap.process_reclaim.get(&HarnessKind::Pi)),
                    false,
                ))
                .child(render_kv_row(
                    theme,
                    "agy ACP",
                    harness_status_label(snap.process_reclaim.get(&HarnessKind::Agy)),
                    false,
                )),
        )
        .child(
            render_section_card(theme, "本地 `/` 提示词模板")
                .child(render_kv_row(
                    theme,
                    "已保存模板数量",
                    format!("{} 个", snap.slash_templates.len()),
                    true,
                ))
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .child("完整 `/` 模板表单编辑器与引擎路径配置将在阶段 3（WO-069）接入本页。"),
                ),
        )
}

fn harness_status_label(
    report: Option<&workbench_core::lifecycle::ProcessReclaimReport>,
) -> String {
    match report {
        Some(r) if r.process_running => format!("运行中（{} 子进程）", r.alive_child_processes),
        Some(r) => format!("空闲（{}）", r.message),
        None => "待机（按需懒启动）".to_string(),
    }
}
