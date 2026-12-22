use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::Input;
use gpui_kit_assets::IconName;
use workbench_core::model::{
    HarnessKind, WorkspaceProject, WorktreePolicy, is_uncategorized_workspace_id,
};
use workbench_core::theme::SignalPriority;

use crate::settings::SettingsWindow;
use crate::sidebar::peer_panel::small_copy_button;
use crate::theme::GpuiTheme;

use super::{render_choice_pill, render_inspector_section, render_segmented_tray};

/// Canonical 3-tier Worktree policy options exposed inline on every ordinary workspace row (`WO-118`).
///
/// Strictly contains only `Allow` / `Prefer` / `Forbid` (no ask option).
pub const WORKSPACE_WORKTREE_POLICY_OPTIONS: [(WorktreePolicy, &str); 3] = [
    (WorktreePolicy::Allow, "允许"),
    (WorktreePolicy::Prefer, "优先"),
    (WorktreePolicy::Forbid, "禁用"),
];

const HARNESS_PREF_OPTIONS: [(Option<HarnessKind>, &str); 4] = [
    (None, "跟随全局"),
    (Some(HarnessKind::Codex), "Codex"),
    (Some(HarnessKind::Pi), "Pi"),
    (Some(HarnessKind::Agy), "agy"),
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
    let copied_key = window_view.copied_key();

    div()
        .flex()
        .flex_col()
        .gap(px(20.))
        .child(render_add_workspace_section(
            theme,
            workspace_input,
            has_path_input,
            snap.workspaces.len(),
            cx,
        ))
        .child(render_workspaces_list_section(
            theme,
            &snap.workspaces,
            snap.active_workspace_id.as_deref(),
            &snap.project_default_harnesses,
            &snap.shared_workspaces,
            copied_key,
            cx,
        ))
}

fn render_add_workspace_section(
    theme: &GpuiTheme,
    workspace_input: &gpui::Entity<gpui_component::input::InputState>,
    has_path_input: bool,
    total_count: usize,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let desc = format!("共 {total_count} 个已登记目录 · 在此调整策略不打断主窗口当前会话");
    render_inspector_section(theme, "添加本地工作区", Some(&desc)).child(
        div()
            .pt(px(12.))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .child(Input::new(workspace_input).text_size(px(theme.typo.ui_size))),
            )
            .child(
                div()
                    .id("settings-btn-submit-workspace-path")
                    .h(theme.space_control_h)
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
            )
            .child(
                div()
                    .id("settings-btn-browse-workspace")
                    .h(theme.space_control_h)
                    .px(px(12.))
                    .rounded(theme.r_control)
                    .bg(theme.brand)
                    .cursor_pointer()
                    .hover(|s| s.opacity(0.9))
                    .active(|s| s.bg(theme.brand_press))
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
                            .text_color(theme.brand_fg),
                    )
                    .child(
                        div()
                            .text_size(px(theme.typo.caption_size))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.brand_fg)
                            .child("添加本地目录…"),
                    ),
            ),
    )
}

#[allow(clippy::too_many_arguments)]
fn render_workspaces_list_section(
    theme: &GpuiTheme,
    workspaces: &[WorkspaceProject],
    main_active_id: Option<&str>,
    default_harnesses: &std::collections::BTreeMap<String, HarnessKind>,
    shared_workspaces: &[workbench_core::peer::SharedWorkspaceRecord],
    copied_key: Option<&str>,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let mut section = render_inspector_section(
        theme,
        "已登记工作区与独立 Worktree 策略",
        Some("大型项目建议设为禁用 · 移除工作区时历史会话自动迁移到「未分类」"),
    );

    if workspaces.is_empty() {
        return section.child(
            div()
                .py(px(18.))
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_faint)
                .child("暂无已登记工作区。点击上方「添加本地目录…」或输入本地路径即可打开新项目。"),
        );
    }

    let total = workspaces.len();
    for (idx, ws) in workspaces.iter().enumerate() {
        let is_last = idx + 1 == total;
        let is_main_active = main_active_id == Some(ws.id.as_str());
        let default_harness = default_harnesses.get(&ws.id).copied();
        let shared_record = shared_workspaces.iter().find(|sw| sw.project_id == ws.id);
        section = section.child(render_workspace_inspector_row(
            theme,
            idx,
            ws,
            is_main_active,
            default_harness,
            shared_record,
            copied_key,
            is_last,
            cx,
        ));
    }

    section
}

#[allow(clippy::too_many_arguments)]
fn render_workspace_inspector_row(
    theme: &GpuiTheme,
    idx: usize,
    ws: &WorkspaceProject,
    is_main_active: bool,
    default_harness: Option<HarnessKind>,
    shared_record: Option<&workbench_core::peer::SharedWorkspaceRecord>,
    copied_key: Option<&str>,
    is_last: bool,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let is_uncategorized = is_uncategorized_workspace_id(&ws.id);
    let is_shared = shared_record.is_some_and(|r| r.enabled);
    let existing_shared_id = shared_record.map(|r| r.shared_workspace_id.clone());
    let copy_key = format!("settings-ws-shared-id-{}", ws.id);
    let is_copied = copied_key == Some(copy_key.as_str());
    let err_sig = theme.signal(SignalPriority::Error);
    let warn_sig = theme.signal(SignalPriority::Pending);

    let ws_id_new = ws.id.clone();
    let ws_path_open = ws.path.clone();
    let ws_id_share = ws.id.clone();
    let toggle_shared_id = existing_shared_id.clone();
    let ws_id_remove = ws.id.clone();
    let ws_name_remove = ws.name.clone();

    div()
        .id(SharedString::from(format!("settings-ws-row-{idx}")))
        .w_full()
        .py(px(12.))
        .when(!is_last, |row| row.border_b_1().border_color(theme.line))
        .flex()
        .flex_col()
        .gap(px(8.))
        // Top row: workspace identity (left) + Worktree segmented control & Remove button (right)
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .flex_wrap()
                .gap(px(12.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(220.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.))
                        .child(
                            svg()
                                .path(IconName::Folder.path())
                                .size(px(15.))
                                .flex_shrink_0()
                                .text_color(if is_uncategorized {
                                    theme.text_faint
                                } else {
                                    theme.brand
                                }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(6.))
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.ui_sm_size))
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(theme.text)
                                                .truncate()
                                                .child(ws.name.clone()),
                                        )
                                        .when(is_uncategorized, |row| {
                                            row.child(badge_chip(theme, "内置", theme.inset, theme.line, theme.text_faint))
                                        })
                                        .when(is_main_active, |row| {
                                            row.child(badge_chip(
                                                theme,
                                                "主窗当前",
                                                theme.accent_soft,
                                                theme.brand.opacity(0.35),
                                                theme.brand,
                                            ))
                                        })
                                        .when(ws.is_unity_project, |row| {
                                            row.child(badge_chip(
                                                theme,
                                                "Unity · 建议禁用",
                                                warn_sig.bg,
                                                warn_sig.border,
                                                warn_sig.ink,
                                            ))
                                        })
                                        .when(is_shared, |row| {
                                            row.child(badge_chip(
                                                theme,
                                                "已共享",
                                                theme.panel,
                                                theme.line_strong,
                                                theme.text_muted,
                                            ))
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
                .child(if is_uncategorized {
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .child("内置默认区 · 承接已移除工作区的历史会话")
                        .into_any_element()
                } else {
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.))
                        .flex_shrink_0()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .font(theme.fonts.mono_font.clone())
                                        .text_size(theme.fonts.micro_label())
                                        .text_color(theme.text_faint)
                                        .child("Worktree"),
                                )
                                .child(render_segmented_tray(theme).children(
                                    WORKSPACE_WORKTREE_POLICY_OPTIONS.into_iter().map(
                                        |(policy, label)| {
                                            let selected = ws.worktree_policy == policy;
                                            let pid = ws.id.clone();
                                            let pill_id = SharedString::from(format!(
                                                "settings-ws-wt-{idx}-{}",
                                                policy.code()
                                            ));
                                            if selected && policy == WorktreePolicy::Forbid {
                                                div()
                                                    .id(pill_id)
                                                    .h(px(26.))
                                                    .px(px(9.))
                                                    .rounded(theme.r_chip)
                                                    .cursor_pointer()
                                                    .bg(err_sig.bg)
                                                    .border_1()
                                                    .border_color(err_sig.border)
                                                    .hover(|s| s.opacity(0.9))
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(5.))
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.set_project_worktree_policy(
                                                            pid.clone(),
                                                            policy,
                                                            cx,
                                                        );
                                                    }))
                                                    .child(
                                                        div()
                                                            .w(px(5.))
                                                            .h(px(5.))
                                                            .rounded_full()
                                                            .bg(err_sig.dot),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(theme.typo.caption_size))
                                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                                            .text_color(err_sig.ink)
                                                            .child(label),
                                                    )
                                                    .into_any_element()
                                            } else {
                                                render_choice_pill(pill_id, label, selected, theme)
                                                    .h(px(26.))
                                                    .px(px(9.))
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.set_project_worktree_policy(
                                                            pid.clone(),
                                                            policy,
                                                            cx,
                                                        );
                                                    }))
                                                    .into_any_element()
                                            }
                                        },
                                    ),
                                )),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("settings-ws-remove-{idx}")))
                                .min_w(px(crate::theme::MIN_DANGEROUS_HIT_SIZE))
                                .h(px(28.))
                                .px(px(10.))
                                .rounded(theme.r_control)
                                .bg(gpui::transparent_black())
                                .border_1()
                                .border_color(err_sig.border)
                                .cursor_pointer()
                                .hover(move |s| s.bg(err_sig.bg))
                                .active(|s| s.bg(theme.press_danger_bg()))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.request_remove_workspace(
                                        ws_id_remove.clone(),
                                        ws_name_remove.clone(),
                                        cx,
                                    );
                                }))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(err_sig.ink)
                                        .child("移除"),
                                ),
                        )
                        .into_any_element()
                }),
        )
        // Secondary compact row: quick actions, per-workspace default engine, shared whitelist
        .child(
            div()
                .pl(px(25.))
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .id(SharedString::from(format!("settings-ws-new-thread-{idx}")))
                                .h(px(26.))
                                .px(px(8.))
                                .rounded(theme.r_chip)
                                .bg(theme.inset)
                                .border_1()
                                .border_color(theme.line)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_new_thread_in_main_window(ws_id_new.clone(), cx);
                                }))
                                .child(
                                    svg()
                                        .path(IconName::MessageSquare.path())
                                        .size(px(11.))
                                        .text_color(theme.text_muted),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text)
                                        .child("新建会话"),
                                ),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("settings-ws-open-dir-{idx}")))
                                .h(px(26.))
                                .px(px(8.))
                                .rounded(theme.r_chip)
                                .bg(theme.inset)
                                .border_1()
                                .border_color(theme.line)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.))
                                .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                                    this.open_workspace_location(
                                        &ws_path_open,
                                        cfg!(unix) && event.modifiers().shift,
                                        cx,
                                    );
                                }))
                                .child(
                                    svg()
                                        .path(IconName::FolderOpen.path())
                                        .size(px(11.))
                                        .text_color(theme.text_muted),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text_muted)
                                        .child("打开目录"),
                                ),
                        )
                        .when(!is_uncategorized, |row| {
                            row.child(
                                div()
                                    .id(SharedString::from(format!(
                                        "settings-ws-toggle-shared-{idx}"
                                    )))
                                    .h(px(26.))
                                    .px(px(8.))
                                    .rounded(theme.r_chip)
                                    .bg(if is_shared {
                                        theme.accent_soft
                                    } else {
                                        theme.inset
                                    })
                                    .border_1()
                                    .border_color(if is_shared {
                                        theme.brand.opacity(0.4)
                                    } else {
                                        theme.line
                                    })
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover))
                                    .flex()
                                    .items_center()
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
                                            .text_color(if is_shared {
                                                theme.brand
                                            } else {
                                                theme.text_muted
                                            })
                                            .child(if is_shared {
                                                "停用共享"
                                            } else {
                                                "开放共享"
                                            }),
                                    ),
                            )
                        })
                        .when_some(existing_shared_id.filter(|_| is_shared), |row, sw_id| {
                            let sw_copy = sw_id.clone();
                            row.child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.))
                                    .child(
                                        div()
                                            .font(theme.fonts.mono_font.clone())
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(theme.text_faint)
                                            .child(sw_id),
                                    )
                                    .child(small_copy_button(
                                        SharedString::from(format!(
                                            "settings-ws-copy-shared-{idx}"
                                        )),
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
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .child("默认引擎："),
                        )
                        .children(HARNESS_PREF_OPTIONS.into_iter().enumerate().map(
                            |(h_idx, (target_kind, label))| {
                                let selected = default_harness == target_kind;
                                let pid = ws.id.clone();
                                render_choice_pill(
                                    SharedString::from(format!("settings-ws-harness-{idx}-{h_idx}")),
                                    label,
                                    selected,
                                    theme,
                                )
                                .h(px(24.))
                                .px(px(7.))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_project_default_harness(pid.clone(), target_kind, cx);
                                }))
                            },
                        )),
                ),
        )
}

fn badge_chip(
    theme: &GpuiTheme,
    label: &'static str,
    bg: gpui::Hsla,
    border: gpui::Hsla,
    fg: gpui::Hsla,
) -> impl IntoElement {
    div()
        .px(px(6.))
        .h(px(20.))
        .rounded(theme.r_chip)
        .bg(bg)
        .border_1()
        .border_color(border)
        .flex()
        .items_center()
        .child(
            div()
                .text_size(theme.fonts.micro_label())
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(fg)
                .child(label),
        )
}
