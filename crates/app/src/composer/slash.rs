//! Unified `/` autocomplete overlay and lightweight 3-field prompt template manager modal (`V3-10`).
//!
//! Renders cleanly above the shared composer card via a per-render GPUI [`SlashMenuOverlayState`]
//! global updated by `WorkbenchShell::render`, keeping `thread/mod.rs` untouched while working
//! identically in both `CenteredEmpty` and `BottomDock` placements.

use gpui::{
    Context, Entity, InteractiveElement, IntoElement, ParentElement, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit_assets::IconName;
use workbench_core::model::{
    AgyCommandsSource, AgySlashCommand, HarnessKind, HarnessSlashCommand, SlashMenuProjection,
    SlashPromptTemplate, SlashSkillEntry, SlashSkillSource, SlashTriggerMatch, ThinkingLevel,
    format_skill_invocation_text,
};

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;
use workbench_core::theme::SignalPriority;

/// Per-render snapshot synced into GPUI Global state by `WorkbenchShell::render` before rendering
/// the composer card, avoiding invasive prop threading through `thread/mod.rs`.
#[derive(Debug, Clone, Default)]
pub struct SlashMenuOverlayState {
    pub open: bool,
    pub projection: SlashMenuProjection,
    pub selected_index: usize,
    pub scroll_handle: ScrollHandle,
    pub scroll_to_selected: bool,
}

impl gpui::Global for SlashMenuOverlayState {}

/// Kind of confirmed `/` command chip rendered inside the composer (`WO-063`, `WO-009`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmedSlashKind {
    AgyCommand,
    HarnessCommand {
        harness: HarnessKind,
    },
    Skill {
        source: SlashSkillSource,
    },
    LocalTemplate {
        body: String,
        config_summary: Option<String>,
    },
}

/// Confirmed `/` command selected from the autocomplete popover (never populated by raw typing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmedSlashCommand {
    pub name: String,
    pub kind: ConfirmedSlashKind,
}

impl ConfirmedSlashCommand {
    pub fn display_command(&self) -> String {
        format!("/{}", self.name)
    }

    pub fn kind_badge(&self) -> &str {
        match &self.kind {
            ConfirmedSlashKind::AgyCommand => "agy 指令",
            ConfirmedSlashKind::HarnessCommand { harness } => match harness {
                HarnessKind::Codex => "Codex 指令",
                HarnessKind::Pi => "Pi 指令",
                HarnessKind::Agy => "agy 指令",
            },
            ConfirmedSlashKind::Skill { source, .. } => source.badge_label(),
            ConfirmedSlashKind::LocalTemplate { .. } => "模板",
        }
    }

    pub fn config_summary(&self) -> Option<&str> {
        match &self.kind {
            ConfirmedSlashKind::AgyCommand
            | ConfirmedSlashKind::HarnessCommand { .. }
            | ConfirmedSlashKind::Skill { .. } => None,
            ConfirmedSlashKind::LocalTemplate { config_summary, .. } => config_summary.as_deref(),
        }
    }

    /// Combines the confirmed command/template with the remaining composer textarea text on submit.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn compose_submit_text(&self, body_text: &str) -> String {
        self.compose_submit_text_for_harness(HarnessKind::Agy, body_text)
    }

    /// Combines the confirmed command/skill/template with `body_text` formatted for `harness` (`WO-009`).
    pub fn compose_submit_text_for_harness(&self, harness: HarnessKind, body_text: &str) -> String {
        match &self.kind {
            ConfirmedSlashKind::AgyCommand | ConfirmedSlashKind::HarnessCommand { .. } => {
                if body_text.trim().is_empty() {
                    format!("/{}", self.name)
                } else {
                    format!("/{} {}", self.name, body_text.trim_start())
                }
            }
            ConfirmedSlashKind::Skill { .. } => {
                format_skill_invocation_text(harness, &self.name, body_text)
            }
            ConfirmedSlashKind::LocalTemplate { body, .. } => {
                if body_text.trim().is_empty() {
                    body.clone()
                } else {
                    format!("{}\n\n{}", body.trim_end(), body_text.trim())
                }
            }
        }
    }
}

/// Per-render snapshot of the active confirmed `/` command chip synced by `WorkbenchShell::render`.
#[derive(Debug, Clone, Default)]
pub struct ConfirmedSlashCommandState {
    pub active: Option<ConfirmedSlashCommand>,
}

impl gpui::Global for ConfirmedSlashCommandState {}

/// Removes the triggering `/query` span when confirming a `/` command chip, preserving any other
/// arguments/text around it cleanly.
pub fn strip_slash_trigger_for_chip(
    current_text: &str,
    trigger: Option<&SlashTriggerMatch>,
) -> String {
    let Some(tr) = trigger else {
        return current_text.to_string();
    };
    let start = tr.start_byte.min(current_text.len());
    let end = tr.end_byte.min(current_text.len()).max(start);
    let before = &current_text[..start];
    let after = &current_text[end..];
    if before.is_empty() {
        after.strip_prefix(' ').unwrap_or(after).to_string()
    } else if after.is_empty() {
        before.strip_suffix(' ').unwrap_or(before).to_string()
    } else if before.ends_with(char::is_whitespace) && after.starts_with(' ') {
        format!("{before}{}", &after[1..])
    } else {
        format!("{before}{after}")
    }
}

/// Props for the root-level local `/` 3-field prompt template manager modal.
pub struct SlashTemplateModalProps<'a> {
    pub templates: &'a [SlashPromptTemplate],
    pub editing_original_name: Option<&'a str>,
    pub name_input: &'a Entity<InputState>,
    pub desc_input: &'a Entity<InputState>,
    pub model_input: &'a Entity<InputState>,
    pub body_textarea: &'a Entity<TextareaState>,
    pub selected_harness: Option<HarnessKind>,
    pub selected_thinking: Option<ThinkingLevel>,
    pub feedback: Option<&'a (bool, String)>,
    pub pending_delete_confirm: Option<&'a str>,
    pub saved_inline_check: bool,
}

/// Renders the floating unified `/` completion popover anchored cleanly above the composer dock.
pub fn render_slash_autocomplete_popover(
    theme: &GpuiTheme,
    state: &SlashMenuOverlayState,
    window: &mut Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let pulse_gen = cx
        .try_global::<crate::theme::motion::ShellMotionSnapshot>()
        .map_or(0, |s| s.slash_menu_gen);
    let pulse =
        crate::theme::motion::sample_popover_pulse("popover-pulse-slash", pulse_gen, window, cx);
    let proj = &state.projection;
    let query = proj.query.as_str();
    let header_title = if query.is_empty() {
        match proj.active_harness {
            Some(h) => format!("{} · / 指令、Skills 与模板", h.label()),
            None => "统一 / 指令、Skills 与模板".to_string(),
        }
    } else {
        format!("匹配 /{query}")
    };

    let mut running_idx = 0usize;
    let template_rows: Vec<(usize, SlashPromptTemplate)> = proj
        .local_templates
        .iter()
        .cloned()
        .map(|tpl| {
            let idx = running_idx;
            running_idx += 1;
            (idx, tpl)
        })
        .collect();
    let skill_rows: Vec<(usize, SlashSkillEntry)> = proj
        .skills
        .iter()
        .cloned()
        .map(|skill| {
            let idx = running_idx;
            running_idx += 1;
            (idx, skill)
        })
        .collect();
    let harness_rows: Vec<(usize, HarnessSlashCommand)> = proj
        .harness_commands
        .iter()
        .cloned()
        .map(|cmd| {
            let idx = running_idx;
            running_idx += 1;
            (idx, cmd)
        })
        .collect();
    let regular_rows: Vec<(usize, AgySlashCommand)> = proj
        .agy_commands
        .iter()
        .cloned()
        .map(|cmd| {
            let idx = running_idx;
            running_idx += 1;
            (idx, cmd)
        })
        .collect();
    let folded_rows: Vec<(usize, AgySlashCommand)> = if proj.folded_visible {
        proj.folded_commands
            .iter()
            .cloned()
            .map(|cmd| {
                let idx = running_idx;
                running_idx += 1;
                (idx, cmd)
            })
            .collect()
    } else {
        Vec::new()
    };

    let folded_count = proj.folded_commands.len();
    let folded_auto_expanded = proj.folded_visible && !query.is_empty();
    let agy_badge_label = proj.agy_source.badge_label();
    let agy_badge_live = proj.agy_source == AgyCommandsSource::LiveSession;
    let skills_count_badge = if proj.is_scanning_skills {
        "扫描中…".to_string()
    } else {
        format!("{} 项", skill_rows.len())
    };
    let harness_section_title = match proj.active_harness {
        Some(h) => format!("{} 可用指令", h.label()),
        None => "引擎可用指令".to_string(),
    };

    let mut selected_child_ix = None;
    let mut child_ix = 0usize;
    if !template_rows.is_empty() {
        child_ix += 1; // section_header
        for (idx, _) in &template_rows {
            if *idx == state.selected_index {
                selected_child_ix = Some(child_ix);
            }
            child_ix += 1;
        }
    }
    if !skill_rows.is_empty() {
        child_ix += 1; // section_header
        for (idx, _) in &skill_rows {
            if *idx == state.selected_index {
                selected_child_ix = Some(child_ix);
            }
            child_ix += 1;
        }
    } else if proj.is_scanning_skills {
        child_ix += 1; // scanning hint
    }
    if !harness_rows.is_empty() {
        child_ix += 1; // section_header
        for (idx, _) in &harness_rows {
            if *idx == state.selected_index {
                selected_child_ix = Some(child_ix);
            }
            child_ix += 1;
        }
    }
    if !regular_rows.is_empty() {
        child_ix += 1; // section_header
        for (idx, _) in &regular_rows {
            if *idx == state.selected_index {
                selected_child_ix = Some(child_ix);
            }
            child_ix += 1;
        }
    }
    if folded_count > 0 {
        child_ix += 1; // toggle button
        for (idx, _) in &folded_rows {
            if *idx == state.selected_index {
                selected_child_ix = Some(child_ix);
            }
            child_ix += 1;
        }
    }
    if state.scroll_to_selected
        && let Some(target_ix) = selected_child_ix
    {
        state.scroll_handle.scroll_to_item(target_ix);
    }

    div()
        .id("composer-slash-popover")
        .absolute()
        .bottom_full()
        .left(px(0.))
        .right(px(0.))
        .mb(px(8.0 - 4.0 * (1.0 - pulse)))
        .opacity(0.88 + 0.12 * pulse)
        .rounded(theme.r_shell)
        .bg(theme.floating)
        .border_1()
        .border_color(theme.line_strong)
        .shadow(theme.sh_floating.clone())
        .overflow_hidden()
        .flex()
        .flex_col()
        // Header bar
        .child(
            div()
                .px(px(12.))
                .py(px(7.))
                .border_b_1()
                .border_color(theme.line)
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
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child(header_title),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .child("↑↓ 选择 · Enter/Tab 确认 · Esc 关闭"),
                        ),
                )
                .child(
                    div()
                        .id("btn-open-slash-template-manager")
                        .px(px(8.))
                        .h(px(26.))
                        .rounded(theme.r_control)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_slash_template_manager(window, cx);
                        }))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .child(
                            svg()
                                .path(IconName::Plus.path())
                                .size(px(10.5))
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text_muted)
                                .child("管理模板"),
                        ),
                ),
        )
        // Scrollable body
        .child(
            div()
                .id("composer-slash-popover-scroll")
                .max_h(px(300.))
                .overflow_y_scroll()
                .track_scroll(&state.scroll_handle)
                .p(px(6.))
                .flex()
                .flex_col()
                .gap(px(4.))
                // Section 1: Local 3-field prompt templates
                .when(!template_rows.is_empty(), |col| {
                    col.child(section_header(theme, "本地模板（可选 3 字段头）", None, false))
                        .children(template_rows.into_iter().map(|(idx, tpl)| {
                            let is_selected = idx == state.selected_index;
                            let summary = tpl.config_summary();
                            let desc = if !tpl.description.is_empty() {
                                tpl.description.clone()
                            } else {
                                tpl.body.lines().next().unwrap_or("").trim().to_string()
                            };
                            div()
                                .id(SharedString::from(format!("slash-tpl-row-{idx}")))
                                .px(px(8.))
                                .py(px(6.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .when(is_selected, |r| r.bg(theme.active))
                                .when(!is_selected, |r| r.hover(|s| s.bg(theme.hover)))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.select_slash_menu_index(idx, window, cx);
                                }))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(8.))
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
                                                .items_center()
                                                .gap(px(6.))
                                                .child(
                                                    div()
                                                        .font(theme.fonts.mono_font.clone())
                                                        .text_size(px(theme.typo.ui_sm_size))
                                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                                        .text_color(theme.text)
                                                        .child(tpl.display_command()),
                                                )
                                                .when_some(summary, |row, cfg| {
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
                                                                    .child(cfg),
                                                            ),
                                                    )
                                                }),
                                        )
                                        .when(!desc.is_empty(), |item| {
                                            item.child(
                                                div()
                                                    .text_size(px(theme.typo.caption_size))
                                                    .text_color(theme.text_faint)
                                                    .truncate()
                                                    .child(desc),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text_ghost)
                                        .flex_shrink_0()
                                        .child("模板"),
                                )
                        }))
                })
                // Section 2: Installed Skills (workspace + user directories, WO-009)
                .when(!skill_rows.is_empty(), |col| {
                    col.child(section_header(
                        theme,
                        "已安装 Skills",
                        Some(skills_count_badge.as_str()),
                        false,
                    ))
                    .children(skill_rows.into_iter().map(|(idx, skill)| {
                        render_skill_row(theme, idx, &skill, idx == state.selected_index, cx)
                    }))
                })
                .when(proj.skills.is_empty() && proj.is_scanning_skills, |col| {
                    col.child(
                        div()
                            .px(px(10.))
                            .py(px(6.))
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_muted)
                            .child("正在扫描工作区与本机已安装 Skills… Esc 关闭后按原文发送"),
                    )
                })
                // Section 3: Active harness built-in / protocol commands (WO-009)
                .when(!harness_rows.is_empty(), |col| {
                    col.child(section_header(
                        theme,
                        &harness_section_title,
                        Some("内置指令"),
                        false,
                    ))
                    .children(harness_rows.into_iter().map(|(idx, cmd)| {
                        render_harness_command_row(
                            theme,
                            idx,
                            &cmd,
                            idx == state.selected_index,
                            cx,
                        )
                    }))
                })
                // Section 4: agy native commands & skills
                .when(!regular_rows.is_empty(), |col| {
                    col.child(section_header(
                        theme,
                        "agy 原生指令与 Skills",
                        Some(agy_badge_label),
                        agy_badge_live,
                    ))
                    .children(regular_rows.into_iter().map(|(idx, cmd)| {
                        render_agy_command_row(theme, idx, &cmd, idx == state.selected_index, false, cx)
                    }))
                })
                // Section 3: Default-folded conflicting / high-token commands
                .when(folded_count > 0, |col| {
                    let toggle_label = if folded_auto_expanded {
                        format!("更多 / 高耗命令（搜索命中 {folded_count} 项）")
                    } else if proj.folded_visible {
                        format!("更多 / 高耗命令（{folded_count} 项，已展开）")
                    } else {
                        format!("更多 / 高耗命令（{folded_count} 项，默认折叠 · 手输关键词可直接搜索）")
                    };
                    let chevron = if proj.folded_visible {
                        IconName::ChevronDown.path()
                    } else {
                        IconName::ChevronRight.path()
                    };
                    col.child(
                        div()
                            .id("btn-toggle-slash-folded-section")
                            .mt(px(2.))
                            .px(px(8.))
                            .py(px(5.))
                            .rounded(theme.r_control)
                            .bg(theme.inset)
                            .border_1()
                            .border_color(theme.line)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_slash_folded_section(cx);
                            }))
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
                                    .gap(px(5.))
                                    .child(
                                        svg()
                                            .path(chevron)
                                            .size(px(11.))
                                            .text_color(theme.text_faint),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(theme.typo.caption_size))
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(theme.text_muted)
                                            .font_features(theme.tabular_nums())
                                            .child(toggle_label),
                                    ),
                            )
                            .child({
                                let sig = theme.signal(SignalPriority::Pending);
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
                                            .child("冲突/高耗"),
                                    )
                            }),
                    )
                    .children(folded_rows.into_iter().map(|(idx, cmd)| {
                        render_agy_command_row(theme, idx, &cmd, idx == state.selected_index, true, cx)
                    }))
                })
                // Empty state hint
                .when(proj.is_empty() && !proj.is_scanning_skills, |col| {
                    let msg = if query.is_empty() {
                        if proj.active_harness == Some(HarnessKind::Agy)
                            && proj.agy_source == AgyCommandsSource::Empty
                        {
                            "当前尚无已安装 Skills、本地模板或 agy 指令缓存（发送一次 agy 消息后自动同步）；可点击右上角「管理模板」创建本地 / 模板。"
                        } else {
                            "当前尚无已安装 Skills 或本地模板；可点击右上角「管理模板」创建本地 / 模板。"
                        }
                    } else {
                        "未找到匹配的 Skill、指令或本地模板。"
                    };
                    col.child(
                        div()
                            .px(px(10.))
                            .py(px(12.))
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_faint)
                            .child(msg),
                    )
                }),
        )
}

fn section_header(
    theme: &GpuiTheme,
    title: &str,
    badge: Option<&str>,
    badge_live: bool,
) -> impl IntoElement + use<> {
    div()
        .px(px(8.))
        .pt(px(4.))
        .pb(px(2.))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(6.))
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text_faint)
                .child(title.to_string()),
        )
        .when_some(badge, |row, label| {
            let live_sig = theme.signal(SignalPriority::Success);
            row.child(
                div()
                    .px(px(6.))
                    .h(px(24.))
                    .rounded(theme.r_chip)
                    .bg(if badge_live { live_sig.bg } else { theme.inset })
                    .border_1()
                    .border_color(if badge_live {
                        live_sig.border
                    } else {
                        theme.line
                    })
                    .flex()
                    .items_center()
                    .child(
                        div()
                            .text_size(px(theme.typo.caption_size))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(if badge_live {
                                live_sig.ink
                            } else {
                                theme.text_muted
                            })
                            .child(label.to_string()),
                    ),
            )
        })
}

fn render_skill_row(
    theme: &GpuiTheme,
    idx: usize,
    skill: &SlashSkillEntry,
    is_selected: bool,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement + use<> {
    let is_workspace = skill.source == SlashSkillSource::Workspace;
    let badge_label = skill.source.badge_label().to_string();
    let ws_sig = theme.signal(SignalPriority::Success);
    div()
        .id(SharedString::from(format!("slash-skill-row-{idx}")))
        .px(px(8.))
        .py(px(6.))
        .rounded(theme.r_control)
        .cursor_pointer()
        .when(is_selected, |r| r.bg(theme.active))
        .when(!is_selected, |r| r.hover(|s| s.bg(theme.hover)))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.select_slash_menu_index(idx, window, cx);
        }))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .truncate()
                        .child(skill.display_command()),
                )
                .when(!skill.description.is_empty(), |item| {
                    item.child(
                        div()
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_faint)
                            .truncate()
                            .child(skill.description.clone()),
                    )
                }),
        )
        .child(
            div()
                .px(px(6.))
                .h(px(24.))
                .rounded(theme.r_chip)
                .bg(if is_workspace { ws_sig.bg } else { theme.inset })
                .border_1()
                .border_color(if is_workspace {
                    ws_sig.border
                } else {
                    theme.line
                })
                .flex()
                .items_center()
                .flex_shrink_0()
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(if is_workspace {
                            ws_sig.ink
                        } else {
                            theme.text_muted
                        })
                        .child(badge_label),
                ),
        )
}

fn render_harness_command_row(
    theme: &GpuiTheme,
    idx: usize,
    cmd: &HarnessSlashCommand,
    is_selected: bool,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement + use<> {
    let badge_label = format!("{} 指令", cmd.harness.label());
    div()
        .id(SharedString::from(format!("slash-harness-row-{idx}")))
        .px(px(8.))
        .py(px(6.))
        .rounded(theme.r_control)
        .cursor_pointer()
        .when(is_selected, |r| r.bg(theme.active))
        .when(!is_selected, |r| r.hover(|s| s.bg(theme.hover)))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.select_slash_menu_index(idx, window, cx);
        }))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.))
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
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .child(cmd.display_command()),
                        )
                        .when_some(cmd.input_hint.as_ref(), |row, hint| {
                            row.child(
                                div()
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_ghost)
                                    .truncate()
                                    .child(hint.clone()),
                            )
                        }),
                )
                .when(!cmd.description.is_empty(), |item| {
                    item.child(
                        div()
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_faint)
                            .truncate()
                            .child(cmd.description.clone()),
                    )
                }),
        )
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_ghost)
                .flex_shrink_0()
                .child(badge_label),
        )
}

fn render_agy_command_row(
    theme: &GpuiTheme,
    idx: usize,
    cmd: &AgySlashCommand,
    is_selected: bool,
    is_folded: bool,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement + use<> {
    div()
        .id(SharedString::from(format!("slash-agy-row-{idx}")))
        .px(px(8.))
        .py(px(6.))
        .rounded(theme.r_control)
        .cursor_pointer()
        .when(is_selected, |r| r.bg(theme.active))
        .when(!is_selected, |r| r.hover(|s| s.bg(theme.hover)))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.select_slash_menu_index(idx, window, cx);
        }))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.))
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
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .child(cmd.display_command()),
                        )
                        .when_some(cmd.input_hint.as_ref(), |row, hint| {
                            row.child(
                                div()
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_ghost)
                                    .truncate()
                                    .child(hint.clone()),
                            )
                        }),
                )
                .when(!cmd.description.is_empty(), |item| {
                    item.child(
                        div()
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_faint)
                            .truncate()
                            .child(cmd.description.clone()),
                    )
                }),
        )
        .when(is_folded, |row| {
            let sig = theme.signal(SignalPriority::Pending);
            row.child(
                div()
                    .px(px(6.))
                    .h(px(24.))
                    .rounded(theme.r_chip)
                    .bg(sig.bg)
                    .flex()
                    .items_center()
                    .flex_shrink_0()
                    .child(
                        div()
                            .text_size(px(theme.typo.caption_size))
                            .text_color(sig.ink)
                            .child("高耗"),
                    ),
            )
        })
}

/// Renders the root-level modal for creating, editing, and deleting local `/` 3-field templates.
pub fn render_slash_template_modal(
    theme: &GpuiTheme,
    props: SlashTemplateModalProps<'_>,
    _window: &Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let is_editing = props.editing_original_name.is_some();
    let delete_target = props.editing_original_name.map(str::to_string);
    let pending_delete_confirm = props.pending_delete_confirm.map(str::to_string);
    let saved_inline_check = props.saved_inline_check;
    let press_bg = theme.press_bg();
    let press_ink_bg = theme.press_ink_bg();
    let press_danger_bg = theme.press_danger_bg();

    div()
        .id("slash-template-modal-backdrop")
        .absolute()
        .inset_0()
        .bg(theme.bg.opacity(0.68))
        .flex()
        .items_center()
        .justify_center()
        .p(px(20.))
        .on_click(cx.listener(|this, _, _, cx| {
            this.close_slash_template_manager(cx);
        }))
        .child(
            div()
                .id("slash-template-modal-card")
                .relative()
                .w(px(680.))
                .max_w_full()
                .max_h(px(580.))
                .rounded(theme.r_dock)
                .bg(theme.floating)
                .border_1()
                .border_color(theme.line_strong)
                .shadow(theme.sh_dock.clone())
                .overflow_hidden()
                .on_click(|_, _, cx| cx.stop_propagation())
                .flex()
                .flex_col()
                // Modal header
                .child(
                    div()
                        .px(px(18.))
                        .py(px(13.))
                        .border_b_1()
                        .border_color(theme.line)
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_size))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .child("本地 / 提示词模板（轻量 3 字段）"),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text_faint)
                                        .child("仅支持可选 3 字段头（harness / model / thinking）；选中一次性填入输入坞，发送即冻结。"),
                                ),
                        )
                        .child(
                            div()
                                .id("btn-close-slash-template-modal")
                                .w(px(26.))
                                .h(px(26.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.close_slash_template_manager(cx);
                                }))
                                .child(
                                    svg()
                                        .path(IconName::X.path())
                                        .size(px(13.))
                                        .text_color(theme.text_muted),
                                ),
                        ),
                )
                // Split body: left list + right editor
                .child(
                    div()
                        .flex_1()
                        .min_h(px(0.))
                        .flex()
                        .flex_row()
                        // Left template list
                        .child(
                            div()
                                .w(px(210.))
                                .flex_shrink_0()
                                .border_r_1()
                                .border_color(theme.line)
                                .p(px(10.))
                                .flex()
                                .flex_col()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .id("btn-new-slash-template")
                                        .px(px(10.))
                                        .h(px(28.))
                                        .rounded(theme.r_control)
                                        .bg(theme.panel)
                                        .border_1()
                                        .border_color(theme.line_strong)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.begin_new_slash_template(window, cx);
                                        }))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_center()
                                        .gap(px(5.))
                                        .child(
                                            svg()
                                                .path(IconName::Plus.path())
                                                .size(px(12.))
                                                .text_color(theme.text_muted),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.caption_size))
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(theme.text)
                                                .child("新建本地模板"),
                                        ),
                                )
                                .child(
                                    div()
                                        .id("slash-template-list-scroll")
                                        .flex_1()
                                        .overflow_y_scroll()
                                        .flex()
                                        .flex_col()
                                        .gap(px(3.))
                                        .when(props.templates.is_empty(), |col| {
                                            col.child(
                                                div()
                                                    .px(px(6.))
                                                    .py(px(12.))
                                                    .text_size(px(theme.typo.caption_size))
                                                    .text_color(theme.text_ghost)
                                                    .child("暂无本地模板"),
                                            )
                                        })
                                        .children(props.templates.iter().enumerate().map(
                                            |(idx, tpl)| {
                                                let active = props.editing_original_name
                                                    == Some(tpl.name.as_str());
                                                let edit_tpl = tpl.clone();
                                                let cfg = tpl.config_summary();
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "tpl-list-item-{idx}"
                                                    )))
                                                    .px(px(8.))
                                                    .py(px(6.))
                                                    .rounded(theme.r_control)
                                                    .cursor_pointer()
                                                    .when(active, |r| r.bg(theme.active))
                                                    .when(!active, |r| {
                                                        r.hover(|s| s.bg(theme.hover))
                                                    })
                                                    .active(move |s| s.bg(press_bg))
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.edit_slash_template(
                                                                edit_tpl.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                    .flex()
                                                    .flex_col()
                                                    .gap(px(2.))
                                                    .child(
                                                        div()
                                                            .font(theme.fonts.mono_font.clone())
                                                            .text_size(px(theme.typo.ui_sm_size))
                                                            .font_weight(gpui::FontWeight::MEDIUM)
                                                            .text_color(theme.text)
                                                            .truncate()
                                                            .child(tpl.display_command()),
                                                    )
                                                    .when_some(cfg, |row, summary| {
                                                        row.child(
                                                            div()
                                                                .text_size(px(theme.typo.caption_size))
                                                                .text_color(theme.text_faint)
                                                                .truncate()
                                                                .child(summary),
                                                        )
                                                    })
                                            },
                                        )),
                                ),
                        )
                        // Right editor form (strictly 3 optional header fields + body)
                        .child(
                            div()
                                .id("slash-template-editor-scroll")
                                .flex_1()
                                .min_w(px(0.))
                                .overflow_y_scroll()
                                .p(px(14.))
                                .flex()
                                .flex_col()
                                .gap(px(10.))
                                // Name + Description row
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .gap(px(8.))
                                        .child(
                                            div()
                                                .w(px(160.))
                                                .flex()
                                                .flex_col()
                                                .gap(px(4.))
                                                .child(field_label(theme, "命令名（不含 /）"))
                                                .child(
                                                    Input::new(props.name_input)
                                                        .bg(theme.floating)
                                                        .text_color(theme.text)
                                                        .text_size(px(theme.typo.ui_size)),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w(px(0.))
                                                .flex()
                                                .flex_col()
                                                .gap(px(4.))
                                                .child(field_label(theme, "简介（可选）"))
                                                .child(
                                                    Input::new(props.desc_input)
                                                        .bg(theme.floating)
                                                        .text_color(theme.text)
                                                        .text_size(px(theme.typo.ui_size)),
                                                ),
                                        ),
                                )
                                // Header field 1/3: harness
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(4.))
                                        .child(field_label(theme, "1/3 · harness（可选）"))
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .flex_wrap()
                                                .gap(px(5.))
                                                .children(
                                                    [
                                                        (None, "不指定"),
                                                        (Some(HarnessKind::Codex), "Codex"),
                                                        (Some(HarnessKind::Pi), "Pi"),
                                                        (Some(HarnessKind::Agy), "agy"),
                                                    ]
                                                    .into_iter()
                                                    .enumerate()
                                                    .map(|(i, (val, label))| {
                                                        let active = props.selected_harness == val;
                                                        div()
                                                            .id(SharedString::from(format!(
                                                                "tpl-harness-opt-{i}"
                                                            )))
                                                            .px(px(8.))
                                                            .h(px(24.))
                                                            .rounded(theme.r_control)
                                                            .bg(if active {
                                                                theme.active
                                                            } else {
                                                                theme.inset
                                                            })
                                                            .border_1()
                                                            .border_color(if active {
                                                                theme.line_strong
                                                            } else {
                                                                theme.line
                                                            })
                                                            .cursor_pointer()
                                                            .hover(|s| s.bg(theme.hover))
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.set_slash_template_harness(
                                                                        val, cx,
                                                                    );
                                                                },
                                                            ))
                                                            .flex()
                                                            .items_center()
                                                            .child(
                                                                div()
                                                                    .text_size(px(
                                                                        theme.typo.caption_size,
                                                                    ))
                                                                    .text_color(if active {
                                                                        theme.text
                                                                    } else {
                                                                        theme.text_muted
                                                                    })
                                                                    .child(label),
                                                            )
                                                    }),
                                                ),
                                        ),
                                )
                                // Header field 2/3: model
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(4.))
                                        .child(field_label(theme, "2/3 · model（可选模型 ID）"))
                                        .child(
                                            Input::new(props.model_input)
                                                .bg(theme.floating)
                                                .text_color(theme.text)
                                                .text_size(px(theme.typo.ui_size)),
                                        ),
                                )
                                // Header field 3/3: thinking
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(4.))
                                        .child(field_label(theme, "3/3 · thinking（可选思考档位）"))
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .flex_wrap()
                                                .gap(px(5.))
                                                .children(
                                                    [
                                                        (None, "不指定"),
                                                        (Some(ThinkingLevel::Off), "关闭"),
                                                        (Some(ThinkingLevel::Low), "低"),
                                                        (Some(ThinkingLevel::Medium), "中"),
                                                        (Some(ThinkingLevel::High), "高"),
                                                        (Some(ThinkingLevel::Max), "极高"),
                                                    ]
                                                    .into_iter()
                                                    .enumerate()
                                                    .map(|(i, (val, label))| {
                                                        let active = props.selected_thinking == val;
                                                        div()
                                                            .id(SharedString::from(format!(
                                                                "tpl-thinking-opt-{i}"
                                                            )))
                                                            .px(px(8.))
                                                            .h(px(24.))
                                                            .rounded(theme.r_control)
                                                            .bg(if active {
                                                                theme.active
                                                            } else {
                                                                theme.inset
                                                            })
                                                            .border_1()
                                                            .border_color(if active {
                                                                theme.line_strong
                                                            } else {
                                                                theme.line
                                                            })
                                                            .cursor_pointer()
                                                            .hover(|s| s.bg(theme.hover))
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.set_slash_template_thinking(
                                                                        val, cx,
                                                                    );
                                                                },
                                                            ))
                                                            .flex()
                                                            .items_center()
                                                            .child(
                                                                div()
                                                                    .text_size(px(
                                                                        theme.typo.caption_size,
                                                                    ))
                                                                    .text_color(if active {
                                                                        theme.text
                                                                    } else {
                                                                        theme.text_muted
                                                                    })
                                                                    .child(label),
                                                            )
                                                    }),
                                                ),
                                        ),
                                )
                                // Prompt body textarea
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(4.))
                                        .child(field_label(
                                            theme,
                                            "提示词正文（可粘贴含 --- 3 字段头的 Markdown，拒绝非 3 字段）",
                                        ))
                                        .child(
                                            div()
                                                .rounded(theme.r_control)
                                                .bg(theme.inset)
                                                .border_1()
                                                .border_color(theme.line)
                                                .p(px(6.))
                                                .child(
                                                    Textarea::new(props.body_textarea)
                                                        .bg(theme.floating)
                                                        .text_color(theme.text)
                                                        .appearance(false)
                                                        .bordered(false)
                                                        .text_size(px(theme.typo.ui_size)),
                                                ),
                                        ),
                                )
                                // Feedback banner
                                .when_some(props.feedback, |col, (is_err, msg)| {
                                    let fb_sig = if *is_err {
                                        theme.signal(SignalPriority::Error)
                                    } else {
                                        theme.signal(SignalPriority::Success)
                                    };
                                    col.child(
                                        div()
                                            .px(px(10.))
                                            .py(px(6.))
                                            .rounded(theme.r_control)
                                            .bg(fb_sig.bg)
                                            .border_1()
                                            .border_color(fb_sig.border)
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(fb_sig.ink)
                                            .child(msg.clone()),
                                    )
                                })
                                // Footer action buttons
                                .child(
                                    div()
                                        .pt(px(4.))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(8.))
                                        .child(
                                            div().when(is_editing, |wrap| {
                                                let name_to_del =
                                                    delete_target.clone().unwrap_or_default();
                                                let del_sig = theme.signal(SignalPriority::Error);
                                                wrap.child(
                                                    div()
                                                        .id("btn-delete-slash-template")
                                                        .px(px(10.))
                                                        .min_w(px(28.))
                                                        .h(px(28.))
                                                        .rounded(theme.r_control)
                                                        .bg(del_sig.bg)
                                                        .border_1()
                                                        .border_color(del_sig.border)
                                                        .cursor_pointer()
                                                        .hover(move |s| {
                                                            s.bg(del_sig.dot.opacity(0.22))
                                                        })
                                                        .active(move |s| s.bg(press_danger_bg))
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.request_delete_slash_template(
                                                                    name_to_del.clone(),
                                                                    cx,
                                                                );
                                                            },
                                                        ))
                                                        .flex()
                                                        .items_center()
                                                        .child(
                                                            div()
                                                                .text_size(px(
                                                                    theme.typo.caption_size,
                                                                ))
                                                                .font_weight(
                                                                    gpui::FontWeight::MEDIUM,
                                                                )
                                                                .text_color(del_sig.ink)
                                                                .child("删除模板"),
                                                        ),
                                                )
                                            }),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(6.))
                                                .child(
                                                    div()
                                                        .id("btn-cancel-slash-template")
                                                        .px(px(10.))
                                                        .h(px(28.))
                                                        .rounded(theme.r_control)
                                                        .bg(theme.inset)
                                                        .border_1()
                                                        .border_color(theme.line)
                                                        .cursor_pointer()
                                                        .hover(|s| s.bg(theme.hover))
                                                        .active(move |s| s.bg(press_bg))
                                                        .on_click(cx.listener(
                                                            |this, _, _, cx| {
                                                                this.close_slash_template_manager(
                                                                    cx,
                                                                );
                                                            },
                                                        ))
                                                        .flex()
                                                        .items_center()
                                                        .child(
                                                            div()
                                                                .text_size(px(
                                                                    theme.typo.caption_size,
                                                                ))
                                                                .text_color(theme.text_muted)
                                                                .child("关闭"),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .id("btn-save-slash-template")
                                                        .px(px(12.))
                                                        .h(px(28.))
                                                        .rounded(theme.r_control)
                                                        .bg(if saved_inline_check {
                                                            theme.signal_success.opacity(0.16)
                                                        } else {
                                                            theme.ink
                                                        })
                                                        .border_1()
                                                        .border_color(if saved_inline_check {
                                                            theme.signal_success.opacity(0.48)
                                                        } else {
                                                            theme.ink
                                                        })
                                                        .cursor_pointer()
                                                        .when(!saved_inline_check, |btn| {
                                                            btn.hover(|s| s.opacity(0.9))
                                                                .active(move |s| s.bg(press_ink_bg))
                                                        })
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.save_slash_template_form(
                                                                    window, cx,
                                                                );
                                                            },
                                                        ))
                                                        .flex()
                                                        .flex_row()
                                                        .items_center()
                                                        .gap(px(4.))
                                                        .when(saved_inline_check, |btn| {
                                                            btn.child(
                                                                svg()
                                                                    .path(IconName::Check.path())
                                                                    .size(px(12.))
                                                                    .text_color(theme.good_ink),
                                                            )
                                                        })
                                                        .child(
                                                            div()
                                                                .text_size(px(
                                                                    theme.typo.caption_size,
                                                                ))
                                                                .font_weight(
                                                                    gpui::FontWeight::SEMIBOLD,
                                                                )
                                                                .text_color(if saved_inline_check {
                                                                    theme.good_ink
                                                                } else {
                                                                    theme.ink_fg
                                                                })
                                                                .child(if saved_inline_check {
                                                                    "已保存"
                                                                } else {
                                                                    "保存模板"
                                                                }),
                                                        ),
                                                ),
                                        ),
                                ),
                        ),
                )
                .when_some(pending_delete_confirm, |card, target_name| {
                    let err_sig = theme.signal(SignalPriority::Error);
                    let confirm_name = target_name.clone();
                    card.child(
                        div()
                            .id("slash-template-delete-confirm-backdrop")
                            .absolute()
                            .inset_0()
                            .bg(theme.bg.opacity(0.72))
                            .flex()
                            .items_center()
                            .justify_center()
                            .p(px(20.))
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.cancel_delete_slash_template_confirm(cx);
                            }))
                            .child(
                                div()
                                    .id("slash-template-delete-confirm-dialog")
                                    .w(px(380.))
                                    .max_w_full()
                                    .p(px(16.))
                                    .rounded(theme.r_dock)
                                    .bg(theme.floating)
                                    .border_1()
                                    .border_color(err_sig.border)
                                    .shadow(theme.sh_dock.clone())
                                    .flex()
                                    .flex_col()
                                    .gap(px(10.))
                                    .on_click(|_, _, cx| cx.stop_propagation())
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(7.))
                                            .child(
                                                svg()
                                                    .path(IconName::ShieldAlert.path())
                                                    .size(px(15.))
                                                    .text_color(err_sig.ink),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(theme.typo.ui_size))
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .text_color(theme.text)
                                                    .child("确认删除自定义模板？"),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(theme.typo.ui_sm_size))
                                            .text_color(theme.text_muted)
                                            .child(format!(
                                                "将永久删除自定义 `/` 模板「/{target_name}」并立即从主窗补全列表中移除，此操作不可撤销。"
                                            )),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_end()
                                            .gap(px(8.))
                                            .child(
                                                div()
                                                    .id("btn-cancel-delete-slash-template")
                                                    .h(px(30.))
                                                    .min_w(px(28.))
                                                    .px(px(12.))
                                                    .rounded(theme.r_control)
                                                    .bg(theme.panel)
                                                    .border_1()
                                                    .border_color(theme.line_strong)
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(theme.hover))
                                                    .active(move |s| s.bg(press_bg))
                                                    .flex()
                                                    .items_center()
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.cancel_delete_slash_template_confirm(
                                                            cx,
                                                        );
                                                    }))
                                                    .child(
                                                        div()
                                                            .text_size(px(theme.typo.caption_size))
                                                            .text_color(theme.text)
                                                            .child("取消"),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .id("btn-confirm-delete-slash-template")
                                                    .h(px(30.))
                                                    .min_w(px(28.))
                                                    .px(px(12.))
                                                    .rounded(theme.r_control)
                                                    .bg(err_sig.bg)
                                                    .border_1()
                                                    .border_color(err_sig.border)
                                                    .cursor_pointer()
                                                    .hover(move |s| {
                                                        s.bg(err_sig.dot.opacity(0.22))
                                                    })
                                                    .active(move |s| s.bg(press_danger_bg))
                                                    .flex()
                                                    .items_center()
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.delete_slash_template(
                                                                confirm_name.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                    .child(
                                                        div()
                                                            .text_size(px(theme.typo.caption_size))
                                                            .font_weight(
                                                                gpui::FontWeight::SEMIBOLD,
                                                            )
                                                            .text_color(err_sig.ink)
                                                            .child("确认删除"),
                                                    ),
                                            ),
                                    ),
                            ),
                    )
                }),
        )
}

fn field_label(theme: &GpuiTheme, text: &str) -> impl IntoElement {
    div()
        .text_size(px(theme.typo.caption_size))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(theme.text_muted)
        .child(text.to_string())
}
