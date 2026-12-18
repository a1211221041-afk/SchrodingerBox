use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, SharedString, StatefulInteractiveElement,
    Styled, Window, div, prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::Input;
use gpui_kit_assets::IconName;
use workbench_core::model::{HarnessKind, WorkspaceProject, WorktreePolicy};
use workbench_core::theme::SignalPriority;

use crate::settings::SettingsWindow;
use crate::sidebar::peer_panel::small_copy_button;
use crate::theme::GpuiTheme;

use super::render_section_card;

const HARNESS_PREF_OPTIONS: [(Option<HarnessKind>, &str, &str); 4] = [
    (None, "跟随全局", "继承全局默认引擎"),
    (Some(HarnessKind::Codex), "Codex", "Codex CLI app-server"),
    (Some(HarnessKind::Pi), "Pi", "Pi Agent RPC"),
    (Some(HarnessKind::Agy), "agy", "agy ACP"),
];

pub fn render_page(
    theme: &GpuiTheme,
    window_view: &SettingsWindow,
    _window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let snap = window_view.snapshot();
    let workspace_input = window_view.workspace_path_input();
    let has_path_input = !workspace_input.read(cx).value().trim().is_empty();
    let selected_ws = window_view.effective_selected_workspace();
    let selected_id = selected_ws.map(|w| w.id.as_str());
    let copied_key = window_view.copied_key();

    div()
        .flex()
        .flex_col()
        .gap(px(14.))
        .child(render_add_workspace_card(
            theme,
            workspace_input,
            has_path_input,
            snap.workspaces.len(),
            cx,
        ))
        .child(if snap.workspaces.is_empty() {
            render_section_card(theme, "已登记项目")
                .child(
                    div()
                        .py(px(16.))
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .child("暂无已登记工作区。点击上方「＋ 添加本地目录…」或输入本地路径即可打开新项目。"),
                )
                .into_any_element()
        } else {
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_start()
                .gap(px(12.))
                .child(render_workspace_list_pane(
                    theme,
                    &snap.workspaces,
                    selected_id,
                    snap.active_workspace_id.as_deref(),
                    &snap.shared_workspaces,
                    cx,
                ))
                .when_some(selected_ws, |row, ws| {
                    let default_harness = snap.project_default_harnesses.get(&ws.id).copied();
                    let shared_record = snap
                        .shared_workspaces
                        .iter()
                        .find(|sw| sw.project_id == ws.id);
                    row.child(render_workspace_detail_pane(
                        theme,
                        ws,
                        snap.active_workspace_id.as_deref() == Some(ws.id.as_str()),
                        default_harness,
                        shared_record,
                        copied_key,
                        cx,
                    ))
                })
                .into_any_element()
        })
}

fn render_add_workspace_card(
    theme: &GpuiTheme,
    workspace_input: &gpui::Entity<gpui_component::input::InputState>,
    has_path_input: bool,
    total_count: usize,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    render_section_card(theme, "添加本地工作区")
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .child(format!(
                            "已登记 {total_count} 个本地目录；在此查看或调整项目偏好不会打断主窗口当前会话。"
                        )),
                )
                .child(
                    div()
                        .id("settings-btn-browse-workspace")
                        .h(px(30.))
                        .px(px(11.))
                        .rounded(theme.r_control)
                        .bg(theme.ink)
                        .cursor_pointer()
                        .hover(|s| s.opacity(0.9))
                        .active(|s| s.bg(theme.press_ink_bg()))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .flex_shrink_0()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.prompt_add_local_workspace(window, cx);
                        }))
                        .child(
                            svg()
                                .path(IconName::FolderPlus.path())
                                .size(px(13.))
                                .text_color(theme.ink_fg),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.ink_fg)
                                .child("＋ 添加本地目录…"),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(
                    div().flex_1().min_w(px(0.)).child(
                        Input::new(workspace_input).text_size(px(theme.typo.ui_size)),
                    ),
                )
                .child(
                    div()
                        .id("settings-btn-submit-workspace-path")
                        .h(px(28.))
                        .px(px(11.))
                        .rounded(theme.r_control)
                        .bg(if has_path_input {
                            theme.panel
                        } else {
                            theme.inset
                        })
                        .border_1()
                        .border_color(if has_path_input {
                            theme.line_strong
                        } else {
                            theme.line
                        })
                        .when(has_path_input, |btn| {
                            btn.cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.submit_workspace_path(window, cx);
                                }))
                        })
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(if has_path_input {
                                    theme.text
                                } else {
                                    theme.text_ghost
                                })
                                .child("添加"),
                        ),
                ),
        )
}

fn render_workspace_list_pane(
    theme: &GpuiTheme,
    workspaces: &[WorkspaceProject],
    selected_id: Option<&str>,
    main_active_id: Option<&str>,
    shared_workspaces: &[workbench_core::peer::SharedWorkspaceRecord],
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let mut card = div()
        .w(px(236.))
        .flex_shrink_0()
        .rounded(theme.r_shell)
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line)
        .p(px(10.))
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(
            div()
                .px(px(4.))
                .pb(px(2.))
                .font_features(theme.tabular_nums())
                .text_size(px(theme.typo.caption_size))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text_faint)
                .child(format!("项目列表（{}）", workspaces.len())),
        );

    for (idx, ws) in workspaces.iter().enumerate() {
        let is_selected = selected_id == Some(ws.id.as_str());
        let is_main_active = main_active_id == Some(ws.id.as_str());
        let is_shared = shared_workspaces
            .iter()
            .any(|sw| sw.project_id == ws.id && sw.enabled);
        let ws_id = ws.id.clone();

        card = card.child(
            div()
                .id(SharedString::from(format!("settings-ws-item-{idx}")))
                .px(px(9.))
                .py(px(8.))
                .rounded(theme.r_control)
                .cursor_pointer()
                .bg(if is_selected {
                    theme.active
                } else {
                    theme.inset
                })
                .border_1()
                .border_color(if is_selected {
                    theme.line_strong
                } else {
                    theme.line
                })
                .hover(|s| s.bg(theme.hover))
                .active(|s| s.bg(theme.active))
                .flex()
                .flex_col()
                .gap(px(4.))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_workspace_item(ws_id.clone(), cx);
                }))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    svg()
                                        .path(IconName::Folder.path())
                                        .size(px(12.))
                                        .flex_shrink_0()
                                        .text_color(if is_selected {
                                            theme.text
                                        } else {
                                            theme.text_muted
                                        }),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(if is_selected {
                                            gpui::FontWeight::SEMIBOLD
                                        } else {
                                            gpui::FontWeight::MEDIUM
                                        })
                                        .text_color(theme.text)
                                        .truncate()
                                        .child(ws.name.clone()),
                                ),
                        )
                        .when(is_shared, |row| {
                            row.child(
                                div()
                                    .px(px(5.))
                                    .h(px(24.))
                                    .rounded(theme.r_chip)
                                    .bg(theme.panel)
                                    .border_1()
                                    .border_color(theme.line_strong)
                                    .flex()
                                    .items_center()
                                    .flex_shrink_0()
                                    .child(
                                        div()
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(theme.text_muted)
                                            .child("共享"),
                                    ),
                            )
                        }),
                )
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .truncate()
                        .child(ws.path.clone()),
                )
                .when(is_main_active || ws.is_unity_project, |col| {
                    col.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.))
                            .when(is_main_active, |row| {
                                row.child(
                                    div()
                                        .px(px(6.))
                                        .h(px(24.))
                                        .rounded(theme.r_chip)
                                        .bg(theme.panel)
                                        .border_1()
                                        .border_color(theme.line)
                                        .flex()
                                        .items_center()
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.caption_size))
                                                .text_color(theme.text_muted)
                                                .child("主窗当前项目"),
                                        ),
                                )
                            })
                            .when(ws.is_unity_project, |row| {
                                let sig = theme.signal(SignalPriority::Pending);
                                row.child(
                                    div()
                                        .px(px(6.))
                                        .h(px(24.))
                                        .rounded(theme.r_chip)
                                        .bg(sig.bg)
                                        .border_1()
                                        .border_color(sig.border)
                                        .flex()
                                        .items_center()
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.caption_size))
                                                .text_color(sig.ink)
                                                .child("Unity"),
                                        ),
                                )
                            }),
                    )
                }),
        );
    }

    card
}

fn render_workspace_detail_pane(
    theme: &GpuiTheme,
    ws: &WorkspaceProject,
    is_main_active: bool,
    default_harness: Option<HarnessKind>,
    shared_record: Option<&workbench_core::peer::SharedWorkspaceRecord>,
    copied_key: Option<&str>,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let ws_id_new_thread = ws.id.clone();
    let ws_path_explorer = ws.path.clone();
    let ws_id_forbid = ws.id.clone();
    let is_shared = shared_record.is_some_and(|r| r.enabled);
    let existing_shared_id = shared_record.map(|r| r.shared_workspace_id.clone());
    let ws_id_share = ws.id.clone();
    let toggle_shared_id = existing_shared_id.clone();
    let copy_key = format!("settings-ws-shared-id-{}", ws.id);
    let is_copied = copied_key == Some(copy_key.as_str());

    div()
        .flex_1()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .gap(px(12.))
        // Project header & quick actions
        .child(
            div()
                .w_full()
                .rounded(theme.r_shell)
                .bg(theme.raised)
                .border_1()
                .border_color(theme.line)
                .p(px(14.))
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .min_w(px(0.))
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
                                                .text_size(px(theme.typo.ui_size))
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(theme.text)
                                                .truncate()
                                                .child(ws.name.clone()),
                                        )
                                        .when(is_main_active, |row| {
                                            row.child(
                                                div()
                                                    .px(px(6.))
                                                    .h(px(24.))
                                                    .rounded(theme.r_chip)
                                                    .bg(theme.inset)
                                                    .border_1()
                                                    .border_color(theme.line)
                                                    .flex()
                                                    .items_center()
                                                    .child(
                                                        div()
                                                            .text_size(px(theme.typo.caption_size))
                                                            .text_color(theme.text_muted)
                                                            .child("主窗当前"),
                                                    ),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .font(theme.fonts.mono_font.clone())
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text_faint)
                                        .truncate()
                                        .child(ws.path.clone()),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .id("settings-ws-new-thread")
                                .h(px(30.))
                                .px(px(12.))
                                .rounded(theme.r_control)
                                .bg(theme.ink)
                                .cursor_pointer()
                                .hover(|s| s.opacity(0.9))
                                .active(|s| s.bg(theme.press_ink_bg()))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_new_thread_in_main_window(
                                        ws_id_new_thread.clone(),
                                        cx,
                                    );
                                }))
                                .child(
                                    svg()
                                        .path(IconName::MessageSquare.path())
                                        .size(px(12.))
                                        .text_color(theme.ink_fg),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.ink_fg)
                                        .child("在主窗新建会话"),
                                ),
                        )
                        .child(
                            div()
                                .id("settings-ws-open-explorer")
                                .h(px(30.))
                                .px(px(11.))
                                .rounded(theme.r_control)
                                .bg(theme.panel)
                                .border_1()
                                .border_color(theme.line_strong)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.))
                                .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                                    this.open_workspace_location(
                                        &ws_path_explorer,
                                        cfg!(unix) && event.modifiers().shift,
                                        cx,
                                    );
                                }))
                                .child(
                                    svg()
                                        .path(IconName::FolderOpen.path())
                                        .size(px(12.))
                                        .text_color(theme.text),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .child("在资源管理器中打开"),
                                ),
                        ),
                ),
        )
        // Project default harness preference
        .child(
            render_section_card(theme, "项目默认引擎偏好")
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .child("记住该项目新建会话时默认使用的引擎；「跟随全局」将沿用主窗口当前默认选择。"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .children(HARNESS_PREF_OPTIONS.into_iter().enumerate().map(
                            |(idx, (target_kind, label, _desc))| {
                                let selected = default_harness == target_kind;
                                let pid = ws.id.clone();
                                div()
                                    .id(SharedString::from(format!(
                                        "settings-ws-harness-{idx}"
                                    )))
                                    .flex_1()
                                    .h(px(30.))
                                    .px(px(8.))
                                    .rounded(theme.r_control)
                                    .cursor_pointer()
                                    .bg(if selected {
                                        theme.active
                                    } else {
                                        theme.inset
                                    })
                                    .border_1()
                                    .border_color(if selected {
                                        theme.line_strong
                                    } else {
                                        theme.line
                                    })
                                    .hover(|s| s.bg(theme.hover))
                                    .active(|s| s.bg(theme.active))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_project_default_harness(
                                            pid.clone(),
                                            target_kind,
                                            cx,
                                        );
                                    }))
                                    .child(
                                        div()
                                            .text_size(px(theme.typo.caption_size))
                                            .font_weight(if selected {
                                                gpui::FontWeight::SEMIBOLD
                                            } else {
                                                gpui::FontWeight::MEDIUM
                                            })
                                            .text_color(if selected {
                                                theme.text
                                            } else {
                                                theme.text_muted
                                            })
                                            .child(label),
                                    )
                            },
                        )),
                ),
        )
        // Worktree / Unity policy (V3-07)
        .child(
            render_section_card(theme, "Git Worktree 隔离策略（V3-07）")
                .when(ws.is_unity_project, |card| {
                    let warn_sig = theme.signal(SignalPriority::Pending);
                    let already_forbid = ws.worktree_policy == WorktreePolicy::Forbid;
                    card.child(
                        div()
                            .px(px(10.))
                            .py(px(8.))
                            .rounded(theme.r_control)
                            .bg(warn_sig.bg)
                            .border_1()
                            .border_color(warn_sig.border)
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .text_size(px(theme.typo.caption_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(warn_sig.ink)
                                    .child("检测到 Unity 工程（Assets + ProjectSettings），多份 Library 复制开销极高，强烈建议禁用 Worktree。"),
                            )
                            .when(!already_forbid, |banner| {
                                banner.child(
                                    div()
                                        .id("settings-ws-unity-forbid")
                                        .h(px(28.))
                                        .px(px(8.))
                                        .rounded(theme.r_chip)
                                        .bg(theme.ink)
                                        .cursor_pointer()
                                        .hover(|s| s.opacity(0.9))
                                        .active(|s| s.bg(theme.press_ink_bg()))
                                        .flex()
                                        .items_center()
                                        .flex_shrink_0()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.set_project_worktree_policy(
                                                ws_id_forbid.clone(),
                                                WorktreePolicy::Forbid,
                                                cx,
                                            );
                                        }))
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.caption_size))
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(theme.ink_fg)
                                                .child("一键禁用"),
                                        ),
                                )
                            }),
                    )
                })
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .children(WorktreePolicy::all().into_iter().map(|policy| {
                            let selected = ws.worktree_policy == policy;
                            let pid = ws.id.clone();
                            let (bg, border, fg) = if selected {
                                match policy {
                                    WorktreePolicy::Forbid => {
                                        let err = theme.signal(SignalPriority::Error);
                                        (err.bg, err.border, err.ink)
                                    }
                                    WorktreePolicy::Prefer | WorktreePolicy::Allow => (
                                        theme.active,
                                        theme.line_strong,
                                        theme.text,
                                    ),
                                }
                            } else {
                                (theme.inset, theme.line, theme.text_muted)
                            };
                            div()
                                .id(SharedString::from(format!(
                                    "settings-ws-wt-{}",
                                    policy.code()
                                )))
                                .flex_1()
                                .h(px(30.))
                                .px(px(8.))
                                .rounded(theme.r_control)
                                .bg(bg)
                                .border_1()
                                .border_color(border)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_project_worktree_policy(pid.clone(), policy, cx);
                                }))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(if selected {
                                            gpui::FontWeight::SEMIBOLD
                                        } else {
                                            gpui::FontWeight::MEDIUM
                                        })
                                        .text_color(fg)
                                        .child(policy.label()),
                                )
                        })),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .child("策略由 CoreRuntime 在本地委派、workbench-cli、Codex dynamicTools 与远端 Peer RPC 链路统一强制执行。"),
                ),
        )
        // Shared workspace whitelist (sole editing point in the entire app)
        .child(
            render_section_card(theme, "远端共享白名单（全应用唯一编辑点）")
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_muted)
                                .child("开启后，已配对的远程主机可按不透明 ID 访问该项目下的会话（绝不暴露本机真实路径）。"),
                        )
                        .child(
                            div()
                                .id("settings-ws-toggle-shared")
                                .h(px(30.))
                                .px(px(12.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .bg(if is_shared { theme.ink } else { theme.inset })
                                .border_1()
                                .border_color(if is_shared {
                                    theme.ink
                                } else {
                                    theme.line_strong
                                })
                                .hover(|s| {
                                    if is_shared {
                                        s.opacity(0.9)
                                    } else {
                                        s.bg(theme.hover)
                                    }
                                })
                                .active(|s| s.bg(theme.active))
                                .flex()
                                .items_center()
                                .flex_shrink_0()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_shared_workspace_enabled(
                                        ws_id_share.clone(),
                                        toggle_shared_id.clone(),
                                        !is_shared,
                                        cx,
                                    );
                                }))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(if is_shared {
                                            theme.ink_fg
                                        } else {
                                            theme.text
                                        })
                                        .child(if is_shared { "已共享" } else { "开启共享" }),
                                ),
                        ),
                )
                .when_some(existing_shared_id.filter(|_| is_shared), |card, sw_id| {
                    let sw_copy = sw_id.clone();
                    card.child(
                        div()
                            .px(px(10.))
                            .py(px(7.))
                            .rounded(theme.r_control)
                            .bg(theme.inset)
                            .border_1()
                            .border_color(theme.line)
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .font(theme.fonts.mono_font.clone())
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_muted)
                                    .truncate()
                                    .child(format!("共享 ID：{sw_id}")),
                            )
                            .child(small_copy_button(
                                "settings-ws-copy-shared-id",
                                is_copied,
                                theme,
                                cx.listener(move |this, _, _, cx| {
                                    this.copy_text_to_clipboard(
                                        copy_key.clone(),
                                        sw_copy.clone(),
                                        cx,
                                    );
                                }),
                            )),
                    )
                }),
        )
}
