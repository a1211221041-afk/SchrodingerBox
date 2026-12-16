use gpui::{Context, IntoElement, ParentElement, Styled, Window, div, px};
use gpui_component::Sizable as _;
use gpui_component::input::Input;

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
    let workspace_input = window_view.workspace_path_input();

    let mut list_card = render_section_card(theme, "已登记工作区摘要")
        .child(render_kv_row(
            theme,
            "本地工作区数量",
            format!("{} 个", snap.workspaces.len()),
            true,
        ));

    for ws in snap.workspaces.iter().take(6) {
        let active_tag = if snap.active_workspace_id.as_deref() == Some(ws.id.as_str()) {
            " · 当前激活"
        } else {
            ""
        };
        list_card = list_card.child(render_kv_row(
            theme,
            format!("{}{}", ws.name, active_tag),
            format!("{} ({:?})", ws.path, ws.worktree_policy),
            true,
        ));
    }

    div()
        .flex()
        .flex_col()
        .gap(px(14.))
        .child(
            render_section_card(theme, "添加本地工作区（独立设置窗输入控件）")
                .child(Input::new(workspace_input).small())
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .child("按 Enter 可快速登记本地目录；完整 Worktree 策略与共享工作区管理表将在阶段 3（WO-068）迁入本页。"),
                ),
        )
        .child(list_card)
}
