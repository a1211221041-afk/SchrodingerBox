//! Unified floating composer card shared by the centered empty state and the bottom floating dock
//! (M0-10).
//!
//! Features:
//! - Oryn D-draft L2 floating surface (`r-xl = 22 DIP`), hairline border, focus highlight
//! - Interactive model & thinking-level capsule pickers with L2 floating selection menus
//! - Teal "发送" button when idle and high-contrast "停止" button when the active thread is running
//! - Oryn-positioned `11 DIP` bottom status row displaying only real measured elapsed time &
//!   context usage (never fabricating missing values)
//! - Explicit Chinese IME composition awareness (`is_composing` / `marked_range` guard)

pub mod slash;

use gpui::{
    Context, Entity, Focusable as _, InteractiveElement, IntoElement, ParentElement, Render,
    SharedString, StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder as _, px,
    svg,
};
use gpui_component::input::{Textarea, TextareaState};
use gpui_kit_assets::IconName;
use workbench_core::model::{
    DraftAnnotation, HarnessKind, ModelOption, ThinkingLevel, ThreadReference, TurnMetrics,
    format_compact_tokens,
};

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;

/// Drag payload emitted by left-sidebar thread rows and accepted by the composer dock (`M4-08`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraggedThreadRef(pub ThreadReference);

/// Compact Oryn-styled floating drag ghost displayed while dragging a thread (local or remote)
/// into the composer (`M4-08`/`M6-06`).
pub struct ThreadDragPreview {
    reference: ThreadReference,
    host_label: Option<String>,
    theme: GpuiTheme,
}

impl ThreadDragPreview {
    pub fn new(reference: ThreadReference, theme: GpuiTheme) -> Self {
        Self {
            reference,
            host_label: None,
            theme,
        }
    }

    pub fn with_host_label(
        reference: ThreadReference,
        host_label: Option<String>,
        theme: GpuiTheme,
    ) -> Self {
        Self {
            reference,
            host_label,
            theme,
        }
    }
}

impl Render for ThreadDragPreview {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let remote_tag = self
            .reference
            .host_id
            .as_deref()
            .filter(|_| self.reference.is_remote())
            .map(|hid| {
                let raw = self.host_label.as_deref().unwrap_or(hid);
                format!("@{}", crate::sidebar::format_short_host_tag(raw))
            });
        div()
            .px(px(10.))
            .py(px(6.))
            .max_w(px(280.))
            .rounded(theme.r_md)
            .bg(theme.floating)
            .border_1()
            .border_color(theme.brand.opacity(0.65))
            .shadow(theme.sh_md.clone())
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .when_some(remote_tag, |row, tag| {
                row.child(
                    div()
                        .px(px(4.))
                        .h(px(16.))
                        .rounded(theme.r_xs)
                        .bg(theme.caution.opacity(0.16))
                        .border_1()
                        .border_color(theme.caution.opacity(0.42))
                        .flex()
                        .items_center()
                        .flex_shrink_0()
                        .child(
                            div()
                                .text_size(px(9.5))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.caution_ink)
                                .child(tag),
                        ),
                )
            })
            .child(
                div()
                    .px(px(4.))
                    .h(px(16.))
                    .rounded(theme.r_xs)
                    .bg(theme.accent_soft)
                    .border_1()
                    .border_color(theme.brand.opacity(0.35))
                    .flex()
                    .items_center()
                    .flex_shrink_0()
                    .child(
                        div()
                            .text_size(px(9.5))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.accent_ink)
                            .child(self.reference.harness.label()),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .text_size(px(theme.typo.caption_size))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.text)
                    .truncate()
                    .child(self.reference.title.clone()),
            )
    }
}

/// Visual placement of the shared composer card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerPlacement {
    /// Centered hero composer inside the new-thread empty state.
    CenteredEmpty,
    /// Bottom floating dock inside an active thread sheet.
    BottomDock,
}

/// Which floating picker menu is currently open above the composer dock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerPopupMenu {
    Model,
    Thinking,
}

/// Parameters for rendering the unified composer card.
pub struct ComposerCardProps<'a> {
    pub placement: ComposerPlacement,
    pub textarea: &'a Entity<TextareaState>,
    pub can_send: bool,
    pub is_running: bool,
    pub is_submitting: bool,
    pub is_composing: bool,
    pub workspace_name: &'a str,
    pub active_harness: HarnessKind,
    pub selected_model: Option<&'a ModelOption>,
    pub available_models: &'a [ModelOption],
    pub thinking_level: ThinkingLevel,
    pub available_thinking_levels: &'a [ThinkingLevel],
    pub open_menu: Option<ComposerPopupMenu>,
    pub references: &'a [ThreadReference],
    pub annotations: &'a [DraftAnnotation],
    pub paired_peers: &'a [workbench_core::peer::PairedPeerRecord],
    pub turn_metrics: &'a TurnMetrics,
    pub status_left: String,
    pub status_right: String,
}

/// Builds the truthful left & right strings for the `11 DIP` Oryn composer bottom status row.
///
/// Missing metrics (`None`) are strictly omitted rather than fabricated.
pub fn format_composer_status_strip(
    turn_metrics: &TurnMetrics,
    state_label: Option<&str>,
    workspace_name: &str,
    right_panel_auto_collapsed: bool,
    is_empty_state: bool,
) -> (String, String) {
    let mut left_parts = Vec::new();
    if is_empty_state {
        left_parts.push("新会话草稿".to_string());
    } else if let Some(label) = state_label {
        left_parts.push(label.to_string());
    }
    if let Some(elapsed) = turn_metrics.format_elapsed() {
        left_parts.push(format!("运行 {elapsed}"));
    }
    if let Some(context) = turn_metrics.format_context_usage() {
        left_parts.push(context);
    }

    let left = if left_parts.is_empty() {
        format!("工作区 {workspace_name}")
    } else {
        left_parts.join(" · ")
    };

    let right = if right_panel_auto_collapsed {
        "窄窗模式 · 右栏已收起".to_string()
    } else {
        format!("工作区 {workspace_name}")
    };

    (left, right)
}

/// Renders the shared Oryn D-draft floating composer card (L2 surface, `r-xl = 22 DIP`).
pub fn render_composer_card(
    theme: &GpuiTheme,
    props: ComposerCardProps<'_>,
    window: &Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let is_focused = props.textarea.read(cx).focus_handle(cx).is_focused(window);
    let border_color = if is_focused {
        theme.brand.opacity(0.75)
    } else {
        theme.line
    };
    let show_stop =
        props.is_running && !props.is_submitting && props.placement == ComposerPlacement::BottomDock;
    let send_enabled = props.can_send && !props.is_composing && !props.is_submitting;
    let send_bg = if send_enabled {
        theme.brand
    } else {
        theme.raised
    };
    let send_fg = if send_enabled {
        theme.brand_fg
    } else {
        theme.text_ghost
    };
    let send_btn_id = match props.placement {
        ComposerPlacement::CenteredEmpty => "btn-composer-send-empty",
        ComposerPlacement::BottomDock => "btn-composer-send-dock",
    };
    let model_btn_id = match props.placement {
        ComposerPlacement::CenteredEmpty => "btn-composer-model-empty",
        ComposerPlacement::BottomDock => "btn-composer-model-dock",
    };
    let thinking_btn_id = match props.placement {
        ComposerPlacement::CenteredEmpty => "btn-composer-thinking-empty",
        ComposerPlacement::BottomDock => "btn-composer-thinking-dock",
    };
    let slash_btn_id = match props.placement {
        ComposerPlacement::CenteredEmpty => "btn-composer-slash-empty",
        ComposerPlacement::BottomDock => "btn-composer-slash-dock",
    };
    let slash_overlay = cx
        .try_global::<slash::SlashMenuOverlayState>()
        .cloned()
        .unwrap_or_default();
    let slash_open = slash_overlay.open && props.open_menu.is_none();
    let model_label = props
        .selected_model
        .map(|m| m.label.as_str())
        .unwrap_or_else(|| props.active_harness.label());
    let model_open = props.open_menu == Some(ComposerPopupMenu::Model);
    let thinking_open = props.open_menu == Some(ComposerPopupMenu::Thinking);
    let shortcut_hint = if props.is_submitting {
        "正在提交，请稍候…"
    } else if props.is_composing {
        "输入法组合中 · Enter 上屏"
    } else {
        "Enter 发送 · Shift+Enter 换行"
    };
    let _ = props.turn_metrics;

    div()
        .relative()
        .w_full()
        // Floating L2 picker popover rendered cleanly above the composer dock (unclipped)
        .when(slash_open, |wrap| {
            wrap.child(slash::render_slash_autocomplete_popover(
                theme,
                &slash_overlay,
                cx,
            ))
        })
        .when(model_open, |wrap| {
            wrap.child(render_model_popover(
                theme,
                props.active_harness,
                props.available_models,
                props.selected_model.map(|m| m.id.as_str()),
                cx,
            ))
        })
        .when(thinking_open, |wrap| {
            wrap.child(render_thinking_popover(
                theme,
                props.thinking_level,
                props.available_thinking_levels,
                cx,
            ))
        })
        // Main L2 composer card (also serves as GPUI on_drop target for DraggedThreadRef, M4-08)
        .child({
            let drop_border = theme.brand;
            let drop_bg = theme.accent_soft;
            let drop_id = match props.placement {
                ComposerPlacement::CenteredEmpty => "composer-drop-zone-empty",
                ComposerPlacement::BottomDock => "composer-drop-zone-dock",
            };
            div()
                .id(drop_id)
                .w_full()
                .rounded(theme.r_xl)
                .bg(theme.floating)
                .border_1()
                .border_color(border_color)
                .shadow(theme.sh_md.clone())
                .can_drop(|value, _, _| value.is::<DraggedThreadRef>())
                .drag_over::<DraggedThreadRef>(move |style, _, _, _| {
                    style.border_color(drop_border).bg(drop_bg)
                })
                .on_drop(cx.listener(|this, dragged: &DraggedThreadRef, _, cx| {
                    this.drop_thread_reference_into_composer(dragged.0.clone(), cx);
                }))
                .flex()
                .flex_col()
                .overflow_hidden()
                // Multiline input + action bar
                .child(
                    div()
                        .px(px(14.))
                        .pt(px(12.))
                        .pb(px(10.))
                        .flex()
                        .flex_col()
                        .gap(px(10.))
                        // Always keep stable sibling slots above Textarea so attaching or removing
                        // Thread Reference Chips / Draft Annotation Cards NEVER shifts Textarea's
                        // child slot or breaks IME composition.
                        .child(render_reference_chips_slot(
                            theme,
                            props.references,
                            props.paired_peers,
                            cx,
                        ))
                        .child(render_annotation_cards_slot(theme, props.annotations, cx))
                        .child(
                            div()
                                .w_full()
                                .text_size(px(theme.typo.ui_size))
                                .line_height(px(theme.typo.ui_line_height))
                                .child(
                                    Textarea::new(props.textarea)
                                        .appearance(false)
                                        .bordered(false),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                // Interactive model picker capsule
                                .child(
                                    div()
                                        .id(model_btn_id)
                                        .px(px(9.))
                                        .h(px(26.))
                                        .rounded(theme.r_sm)
                                        .bg(if model_open {
                                            theme.accent_soft
                                        } else {
                                            theme.inset
                                        })
                                        .border_1()
                                        .border_color(if model_open {
                                            theme.brand.opacity(0.55)
                                        } else {
                                            theme.line
                                        })
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toggle_composer_menu(
                                                ComposerPopupMenu::Model,
                                                cx,
                                            );
                                        }))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(5.))
                                        .flex_shrink_0()
                                        .child(
                                            svg()
                                                .path(IconName::Sparkles.path())
                                                .size(px(12.))
                                                .text_color(theme.accent_ink),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.caption_size))
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(if model_open {
                                                    theme.accent_ink
                                                } else {
                                                    theme.text_muted
                                                })
                                                .child(model_label.to_string()),
                                        )
                                        .child(
                                            svg()
                                                .path(IconName::ChevronDown.path())
                                                .size(px(11.))
                                                .text_color(theme.text_faint),
                                        ),
                                )
                                // Unified `/` command & 3-field template button
                                .child(
                                    div()
                                        .id(slash_btn_id)
                                        .px(px(8.))
                                        .h(px(26.))
                                        .rounded(theme.r_sm)
                                        .bg(if slash_open {
                                            theme.accent_soft
                                        } else {
                                            theme.inset
                                        })
                                        .border_1()
                                        .border_color(if slash_open {
                                            theme.brand.opacity(0.55)
                                        } else {
                                            theme.line
                                        })
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.toggle_slash_menu_manual(window, cx);
                                        }))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(4.))
                                        .flex_shrink_0()
                                        .child(
                                            div()
                                                .font(theme.fonts.mono_font.clone())
                                                .text_size(px(theme.typo.caption_size))
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(if slash_open {
                                                    theme.accent_ink
                                                } else {
                                                    theme.text_muted
                                                })
                                                .child("/ 指令"),
                                        ),
                                )
                                // Interactive thinking-level capsule
                                .child(
                                    div()
                                        .id(thinking_btn_id)
                                        .px(px(8.))
                                        .h(px(26.))
                                        .rounded(theme.r_sm)
                                        .bg(if thinking_open {
                                            theme.accent_soft
                                        } else {
                                            theme.inset
                                        })
                                        .border_1()
                                        .border_color(if thinking_open {
                                            theme.brand.opacity(0.55)
                                        } else {
                                            theme.line
                                        })
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toggle_composer_menu(
                                                ComposerPopupMenu::Thinking,
                                                cx,
                                            );
                                        }))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(4.))
                                        .flex_shrink_0()
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.caption_size))
                                                .text_color(if thinking_open {
                                                    theme.accent_ink
                                                } else {
                                                    theme.text_muted
                                                })
                                                .child(format!(
                                                    "思考 · {}",
                                                    props.thinking_level.label()
                                                )),
                                        )
                                        .child(
                                            svg()
                                                .path(IconName::ChevronDown.path())
                                                .size(px(11.))
                                                .text_color(theme.text_faint),
                                        ),
                                )
                                // Unified `/` command & 3-field template button
                                .child(
                                    div()
                                        .id(slash_btn_id)
                                        .px(px(8.))
                                        .h(px(26.))
                                        .rounded(theme.r_sm)
                                        .bg(if slash_open {
                                            theme.accent_soft
                                        } else {
                                            theme.inset
                                        })
                                        .border_1()
                                        .border_color(if slash_open {
                                            theme.brand.opacity(0.55)
                                        } else {
                                            theme.line
                                        })
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.toggle_slash_menu_manual(window, cx);
                                        }))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(4.))
                                        .flex_shrink_0()
                                        .child(
                                            div()
                                                .font(theme.fonts.mono_font.clone())
                                                .text_size(px(theme.typo.caption_size))
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(if slash_open {
                                                    theme.accent_ink
                                                } else {
                                                    theme.text_muted
                                                })
                                                .child("/ 指令"),
                                        ),
                                )
                                // Active workspace pill (shown in centered empty state)
                                .when(
                                    props.placement == ComposerPlacement::CenteredEmpty,
                                    |row| {
                                        row.child(
                                            div()
                                                .px(px(8.))
                                                .h(px(26.))
                                                .rounded(theme.r_sm)
                                                .bg(theme.raised)
                                                .border_1()
                                                .border_color(theme.line)
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(5.))
                                                .min_w(px(0.))
                                                .child(
                                                    svg()
                                                        .path(IconName::Folder.path())
                                                        .size(px(12.))
                                                        .flex_shrink_0()
                                                        .text_color(theme.text_faint),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(theme.typo.caption_size))
                                                        .text_color(theme.text_muted)
                                                        .truncate()
                                                        .child(props.workspace_name.to_string()),
                                                ),
                                        )
                                    },
                                )
                                .child(div().flex_1())
                                // Keyboard / IME hint
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(if props.is_composing {
                                            theme.accent_ink
                                        } else {
                                            theme.text_faint
                                        })
                                        .flex_shrink_0()
                                        .child(shortcut_hint),
                                )
                                // Primary action button: Stop while running, teal Send when idle
                                .when(show_stop, |row| {
                                    row.child(
                                        div()
                                            .id("btn-composer-stop-turn")
                                            .h(px(32.))
                                            .px(px(10.))
                                            .rounded(theme.r_md)
                                            .bg(theme.bad.opacity(0.14))
                                            .border_1()
                                            .border_color(theme.bad.opacity(0.5))
                                            .cursor_pointer()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_center()
                                            .gap(px(5.))
                                            .flex_shrink_0()
                                            .hover(|s| s.bg(theme.bad.opacity(0.22)))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.stop_active_turn(cx);
                                            }))
                                            .child(
                                                svg()
                                                    .path(IconName::Square.path())
                                                    .size(px(11.))
                                                    .text_color(theme.bad),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(theme.typo.ui_sm_size))
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .text_color(theme.bad)
                                                    .child("停止"),
                                            ),
                                    )
                                })
                                .when(!show_stop, |row| {
                                    row.child(
                                        div()
                                            .id(send_btn_id)
                                            .h(px(32.))
                                            .when(props.is_submitting, |btn| btn.px(px(10.)))
                                            .when(!props.is_submitting, |btn| btn.w(px(32.)))
                                            .rounded(theme.r_md)
                                            .bg(send_bg)
                                            .border_1()
                                            .border_color(if send_enabled {
                                                theme.brand
                                            } else {
                                                theme.line
                                            })
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_center()
                                            .gap(px(4.))
                                            .flex_shrink_0()
                                            .when(send_enabled, |btn| {
                                                btn.cursor_pointer()
                                                    .hover(|s| s.opacity(0.9))
                                                    .on_click(cx.listener(
                                                        |this, _, window, cx| {
                                                            this.submit_composer(window, cx);
                                                        },
                                                    ))
                                            })
                                            .when(props.is_submitting, |btn| {
                                                btn.child(
                                                    div()
                                                        .text_size(px(theme.typo.caption_size))
                                                        .font_weight(gpui::FontWeight::MEDIUM)
                                                        .text_color(theme.text_ghost)
                                                        .child("发送中…"),
                                                )
                                            })
                                            .when(!props.is_submitting, |btn| {
                                                btn.child(
                                                    svg()
                                                        .path(IconName::ArrowUp.path())
                                                        .size(px(15.))
                                                        .text_color(send_fg),
                                                )
                                            }),
                                    )
                                }),
                        ),
                )
                // Bottom status strip (exact 11 DIP Oryn placement & typography)
                .child(
                    div()
                        .px(px(16.))
                        .h(px(30.))
                        .border_t_1()
                        .border_color(theme.line)
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .truncate()
                                .child(props.status_left),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .flex_shrink_0()
                                .child(props.status_right),
                        ),
                )
        })
}

fn render_annotation_cards_slot(
    theme: &GpuiTheme,
    annotations: &[DraftAnnotation],
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    div()
        .id("composer-annotations-slot")
        .w_full()
        .when(!annotations.is_empty(), |slot| {
            slot.flex()
                .flex_col()
                .gap(px(5.))
                .children(annotations.iter().enumerate().map(|(idx, ann)| {
                    let num = idx + 1;
                    let edit_id = ann.id.clone();
                    let remove_id = ann.id.clone();
                    let quote_preview = ann.compact_quote(52);
                    let note_preview = ann.compact_note(88);

                    div()
                        .id(SharedString::from(format!("composer-ann-card-{idx}")))
                        .w_full()
                        .px(px(8.))
                        .py(px(6.))
                        .rounded(theme.r_md)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.caution.opacity(0.45))
                        .flex()
                        .flex_row()
                        .items_start()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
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
                                        .min_w(px(0.))
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "btn-jump-draft-ann-{idx}"
                                                )))
                                                .px(px(5.))
                                                .h(px(17.))
                                                .rounded(theme.r_xs)
                                                .bg(theme.caution.opacity(0.18))
                                                .border_1()
                                                .border_color(theme.caution.opacity(0.48))
                                                .cursor_pointer()
                                                .hover(|s| s.bg(theme.caution.opacity(0.28)))
                                                .flex()
                                                .items_center()
                                                .flex_shrink_0()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.jump_to_draft_annotation(idx, cx);
                                                }))
                                                .child(
                                                    div()
                                                        .text_size(px(10.))
                                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                                        .text_color(theme.caution_ink)
                                                        .child(format!("#{num}")),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w(px(0.))
                                                .text_size(px(theme.typo.caption_size))
                                                .text_color(theme.text_faint)
                                                .truncate()
                                                .child(format!("「{quote_preview}」")),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .text_color(theme.text)
                                        .truncate()
                                        .child(note_preview),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(3.))
                                .child(
                                    div()
                                        .id(SharedString::from(format!("btn-edit-ann-{idx}")))
                                        .w(px(20.))
                                        .h(px(20.))
                                        .rounded(theme.r_xs)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_edit_draft_annotation(
                                                edit_id.clone(),
                                                window,
                                                cx,
                                            );
                                        }))
                                        .child(
                                            svg()
                                                .path(IconName::Pencil.path())
                                                .size(px(11.))
                                                .text_color(theme.text_muted),
                                        ),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!("btn-remove-ann-{idx}")))
                                        .w(px(20.))
                                        .h(px(20.))
                                        .rounded(theme.r_xs)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.remove_draft_annotation(remove_id.clone(), cx);
                                        }))
                                        .child(
                                            svg()
                                                .path(IconName::X.path())
                                                .size(px(11.))
                                                .text_color(theme.text_faint),
                                        ),
                                ),
                        )
                }))
        })
}

fn render_reference_chips_slot(
    theme: &GpuiTheme,
    references: &[ThreadReference],
    paired_peers: &[workbench_core::peer::PairedPeerRecord],
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    div()
        .id("composer-reference-chips-slot")
        .w_full()
        .when(!references.is_empty(), |slot| {
            slot.flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(6.))
                .children(references.iter().enumerate().map(|(idx, reference)| {
                    let remove_uri = reference.uri.clone();
                    let excerpt_ref = reference.clone();
                    let short_title = format_reference_chip_title(&reference.title);
                    let remote_host_tag = format_reference_host_tag(reference, paired_peers);
                    let (tag_bg, tag_fg) = match reference.harness {
                        HarnessKind::Pi => (theme.accent_soft, theme.accent_ink),
                        HarnessKind::Agy => (theme.good.opacity(0.16), theme.good_ink),
                        HarnessKind::Codex => (theme.inset, theme.text_muted),
                    };
                    div()
                        .id(SharedString::from(format!("composer-ref-chip-{idx}")))
                        .h(px(24.))
                        .pl(px(6.))
                        .pr(px(4.))
                        .max_w(px(360.))
                        .rounded(theme.r_sm)
                        .bg(theme.accent_soft)
                        .border_1()
                        .border_color(if remote_host_tag.is_some() {
                            theme.caution.opacity(0.55)
                        } else {
                            theme.brand.opacity(0.38)
                        })
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .when_some(remote_host_tag, |chip, host_tag| {
                            chip.child(
                                div()
                                    .px(px(4.))
                                    .h(px(15.))
                                    .rounded(theme.r_xs)
                                    .bg(theme.caution.opacity(0.18))
                                    .border_1()
                                    .border_color(theme.caution.opacity(0.42))
                                    .flex()
                                    .items_center()
                                    .flex_shrink_0()
                                    .child(
                                        div()
                                            .text_size(px(9.5))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(theme.caution_ink)
                                            .child(host_tag),
                                    ),
                            )
                        })
                        .child(
                            div()
                                .px(px(4.))
                                .h(px(15.))
                                .rounded(theme.r_xs)
                                .bg(tag_bg)
                                .flex()
                                .items_center()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .text_size(px(9.5))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(tag_fg)
                                        .child(reference.harness.label()),
                                ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .truncate()
                                .child(short_title),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("btn-insert-ref-excerpt-{idx}")))
                                .px(px(5.))
                                .h(px(16.))
                                .rounded(theme.r_xs)
                                .bg(theme.inset)
                                .border_1()
                                .border_color(theme.line)
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .hover(|s| s.bg(theme.hover))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.request_insert_thread_reference_excerpt(
                                        excerpt_ref.clone(),
                                        window,
                                        cx,
                                    );
                                }))
                                .child(
                                    div()
                                        .text_size(px(9.5))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text_muted)
                                        .child("插入摘录"),
                                ),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("btn-remove-ref-chip-{idx}")))
                                .w(px(16.))
                                .h(px(16.))
                                .rounded(theme.r_xs)
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .hover(|s| s.bg(theme.hover))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.remove_draft_reference(remove_uri.clone(), cx);
                                }))
                                .child(
                                    svg()
                                        .path(IconName::X.path())
                                        .size(px(10.5))
                                        .text_color(theme.text_faint),
                                ),
                        )
                }))
        })
}

/// Resolves the compact remote host tag (`@<short_name>`) for a remote [`ThreadReference`].
pub fn format_reference_host_tag(
    reference: &ThreadReference,
    paired_peers: &[workbench_core::peer::PairedPeerRecord],
) -> Option<String> {
    reference
        .host_id
        .as_deref()
        .filter(|_| reference.is_remote())
        .map(|hid| {
            let label = paired_peers
                .iter()
                .find(|p| p.host_id == hid)
                .map(|p| p.display_name.as_str())
                .unwrap_or(hid);
            format!("@{}", crate::sidebar::format_short_host_tag(label))
        })
}

/// Formats a concise display label for a Thread Reference Chip without losing readability.
pub fn format_reference_chip_title(title: &str) -> String {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return "未命名会话".to_string();
    }
    const MAX_CHARS: usize = 24;
    let mut chars = trimmed.chars();
    let short: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        format!("{short}…")
    } else {
        short
    }
}

fn render_model_popover(
    theme: &GpuiTheme,
    active_harness: HarnessKind,
    models: &[ModelOption],
    selected_id: Option<&str>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let harness_label = active_harness.label();
    div()
        .id("composer-model-popover")
        .absolute()
        .bottom_full()
        .left(px(12.))
        .mb(px(6.))
        .w(px(280.))
        .p(px(6.))
        .rounded(theme.r_lg)
        .bg(theme.floating)
        .border_1()
        .border_color(theme.line_strong)
        .shadow(theme.sh_md.clone())
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            div()
                .px(px(8.))
                .py(px(4.))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text_faint)
                        .child(format!("选择 {harness_label} 模型")),
                )
                .child(
                    div()
                        .id("btn-refresh-harness-models")
                        .px(px(6.))
                        .h(px(20.))
                        .rounded(theme.r_xs)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.refresh_active_harness_models(active_harness, cx);
                        }))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(3.))
                        .child(
                            svg()
                                .path(IconName::RotateCcw.path())
                                .size(px(10.))
                                .text_color(theme.text_faint),
                        )
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(theme.text_faint)
                                .child(format!("同步 {harness_label}")),
                        ),
                ),
        )
        .children(models.iter().map(|opt| {
            let is_selected = selected_id == Some(opt.id.as_str());
            let model_id = opt.id.clone();
            let meta = match opt.context_window_tokens {
                Some(win) => format!("{} · {}", opt.harness.label(), format_compact_tokens(win)),
                None => opt.harness.label().to_string(),
            };
            div()
                .id(SharedString::from(format!("model-opt-{}", opt.id)))
                .px(px(8.))
                .py(px(6.))
                .rounded(theme.r_sm)
                .cursor_pointer()
                .when(is_selected, |row| row.bg(theme.accent_soft))
                .when(!is_selected, |row| row.hover(|s| s.bg(theme.hover)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_model(model_id.clone(), cx);
                }))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(if is_selected {
                                    gpui::FontWeight::SEMIBOLD
                                } else {
                                    gpui::FontWeight::NORMAL
                                })
                                .text_color(if is_selected {
                                    theme.accent_ink
                                } else {
                                    theme.text
                                })
                                .child(opt.label.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(theme.text_faint)
                                .child(meta),
                        ),
                )
                .when(is_selected, |row| {
                    row.child(
                        svg()
                            .path(IconName::Check.path())
                            .size(px(13.))
                            .text_color(theme.accent_ink),
                    )
                })
        }))
}

fn render_thinking_popover(
    theme: &GpuiTheme,
    active_level: ThinkingLevel,
    available_levels: &[ThinkingLevel],
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let levels = if available_levels.is_empty() {
        ThinkingLevel::ALL
    } else {
        available_levels
    };
    div()
        .id("composer-thinking-popover")
        .absolute()
        .bottom_full()
        .left(px(136.))
        .mb(px(6.))
        .w(px(196.))
        .p(px(6.))
        .rounded(theme.r_lg)
        .bg(theme.floating)
        .border_1()
        .border_color(theme.line_strong)
        .shadow(theme.sh_md.clone())
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            div()
                .px(px(8.))
                .py(px(4.))
                .text_size(px(theme.typo.caption_size))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.text_faint)
                .child("思考档位"),
        )
        .children(levels.iter().copied().map(|level| {
            let is_selected = active_level == level;
            div()
                .id(SharedString::from(format!("thinking-opt-{}", level.code())))
                .px(px(8.))
                .py(px(6.))
                .rounded(theme.r_sm)
                .cursor_pointer()
                .when(is_selected, |row| row.bg(theme.accent_soft))
                .when(!is_selected, |row| row.hover(|s| s.bg(theme.hover)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_thinking_level(level, cx);
                }))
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
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(if is_selected {
                                    gpui::FontWeight::SEMIBOLD
                                } else {
                                    gpui::FontWeight::NORMAL
                                })
                                .text_color(if is_selected {
                                    theme.accent_ink
                                } else {
                                    theme.text
                                })
                                .child(level.label()),
                        )
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .text_size(px(10.5))
                                .text_color(theme.text_faint)
                                .child(level.code()),
                        ),
                )
                .when(is_selected, |row| {
                    row.child(
                        svg()
                            .path(IconName::Check.path())
                            .size(px(13.))
                            .text_color(theme.accent_ink),
                    )
                })
        }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_strip_omits_unmeasured_metrics_and_formats_real_values() {
        let empty = TurnMetrics::empty();
        let (left_empty, right_empty) =
            format_composer_status_strip(&empty, None, "gpui-harness-workbench", false, true);
        assert_eq!(left_empty, "新会话草稿");
        assert!(!left_empty.contains("0s"));
        assert!(!left_empty.contains("上下文"));
        assert_eq!(right_empty, "工作区 gpui-harness-workbench");

        let real = TurnMetrics {
            elapsed_secs: Some(14),
            context_used_tokens: Some(38_400),
            context_window_tokens: Some(200_000),
        };
        let (left_real, right_narrow) = format_composer_status_strip(
            &real,
            Some("运行中"),
            "gpui-harness-workbench",
            true,
            false,
        );
        assert_eq!(left_real, "运行中 · 运行 14s · 上下文 38.4k / 200k (19%)");
        assert_eq!(right_narrow, "窄窗模式 · 右栏已收起");
    }

    #[test]
    fn reference_chip_title_truncates_cleanly_and_handles_empty() {
        assert_eq!(format_reference_chip_title("   "), "未命名会话");
        assert_eq!(format_reference_chip_title("短标题"), "短标题");
        let long = "这是一个非常非常非常非常非常非常非常非常长的子会话标题用于测试截断";
        let formatted = format_reference_chip_title(long);
        assert!(formatted.ends_with('…'));
        assert_eq!(formatted.chars().count(), 25);
    }

    #[test]
    fn wo_032_reference_host_tag_resolves_paired_peer_display_name_and_local_none() {
        use workbench_core::peer::PairedPeerRecord;

        let local_ref = ThreadReference::local("thr-local-1", "本地会话", HarnessKind::Pi);
        let remote_named =
            ThreadReference::remote("wb-office-01", "rthr-1", "远端会话", HarnessKind::Codex);
        let remote_fallback = ThreadReference::remote(
            "wb-unlisted-host-abcdef",
            "rthr-2",
            "未命名节点会话",
            HarnessKind::Agy,
        );
        let peers = vec![PairedPeerRecord {
            host_id: "wb-office-01".into(),
            display_name: "Office Workstation".into(),
            cert_sha256: "a".repeat(64),
            endpoints: vec!["100.64.0.10:49152".into()],
            relay_url: None,
            paired_at_ms: 1000,
            updated_at_ms: 2000,
            revoked: false,
        }];

        assert_eq!(format_reference_host_tag(&local_ref, &peers), None);
        assert_eq!(
            format_reference_host_tag(&remote_named, &peers),
            Some("@Office Works…".to_string())
        );
        let fallback_tag = format_reference_host_tag(&remote_fallback, &peers)
            .expect("remote fallback tag must be present");
        assert!(fallback_tag.starts_with('@'));
        assert!(fallback_tag.ends_with('…'));
    }

    #[test]
    fn manual_excerpt_insertion_formats_quote_and_bumps_draft_version() {
        use workbench_core::model::{
            WorkbenchStore, append_excerpt_to_draft_text, format_manual_thread_excerpt_block,
        };

        let mut store = WorkbenchStore::with_demo_data();
        let active_id = store.active_thread_id.clone();
        let chip = ThreadReference::local("thr-ref-9", "排障记录", HarnessKind::Codex);
        let p1 = store
            .attach_draft_reference(active_id.as_deref(), chip.clone())
            .expect("attach chip");
        let v1 = p1.version;

        let block = format_manual_thread_excerpt_block(
            &chip.title,
            &chip.canonical_uri(),
            "根因是未关闭旧句柄。",
            true,
        );
        assert!(block.contains("thread://thr-ref-9"));
        assert!(block.contains("已按字节上限截断"));

        let merged = append_excerpt_to_draft_text("请继续核对：", &block);
        let p2 = store.set_draft_text(active_id.as_deref(), merged.clone());
        assert_eq!(p2.version, v1 + 1);
        assert_eq!(p2.references.len(), 1);
        assert!(p2.text.contains("根因是未关闭旧句柄。"));
    }

    #[test]
    fn cross_host_reference_chip_canonical_uri_dedup_draft_version_and_offline_cached_excerpt() {
        use workbench_core::model::{
            SequencedTranscriptItem, ThreadRunState, TranscriptItem, TranscriptPage,
            WorkbenchStore, append_excerpt_to_draft_text, format_manual_thread_excerpt_block,
        };
        use workbench_core::peer::RemoteThreadSummary;

        let mut store = WorkbenchStore::with_demo_data();
        let active_local = store.active_thread_id.clone();

        let remote_summary = RemoteThreadSummary {
            host_id: "wb-office-01".into(),
            shared_workspace_id: "sws-alpha".into(),
            thread_id: "rthr-42".into(),
            title: "远端性能优化报告".into(),
            harness: HarnessKind::Pi,
            state: ThreadRunState::Completed,
            updated_label: "刚刚".into(),
            updated_at_ms: 3000,
            total_transcript_items: 1,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            pending_interaction_count: 0,
        };
        let remote_ref = remote_summary.to_reference();
        assert!(remote_ref.is_remote());
        assert_eq!(remote_ref.uri, "thread://wb-office-01/rthr-42");
        assert_eq!(remote_ref.canonical_uri(), "thread://wb-office-01/rthr-42");

        // Drag/right-click remote thread into local composer: bumps draft_version and deduplicates.
        let p1 = store
            .attach_draft_reference(active_local.as_deref(), remote_ref.clone())
            .expect("attach remote chip");
        assert_eq!(p1.version, 1);
        assert_eq!(p1.references.len(), 1);
        assert_eq!(p1.references[0].canonical_uri(), "thread://wb-office-01/rthr-42");
        assert!(
            store
                .attach_draft_reference(active_local.as_deref(), remote_ref.clone())
                .is_none(),
            "duplicate cross-host chip must be deduplicated"
        );
        assert_eq!(store.draft_version_for(active_local.as_deref()), 1);

        // Open remote thread to cache a local view, then verify bounded offline excerpt insertion.
        store.apply_remote_thread_opened(
            "wb-office-01".into(),
            remote_summary,
            TranscriptPage {
                thread_id: "rthr-42".into(),
                items: vec![SequencedTranscriptItem {
                    item_seq: 1,
                    item: TranscriptItem::assistant(
                        "r-ans-1",
                        "优化后 Release 私有工作集降至 24.1 MiB。",
                        "刚刚",
                        false,
                    ),
                }],
                earliest_seq: Some(1),
                latest_seq: Some(1),
                total_items: 1,
                has_more: false,
                payload_blobs: Vec::new(),
            },
            101,
        );
        let (snippet, seq, truncated) = store
            .extract_cached_remote_excerpt(&remote_ref, 512)
            .expect("offline cached excerpt available");
        assert_eq!(seq, Some(1));
        assert!(!truncated);
        assert!(snippet.contains("24.1 MiB"));

        let remote_draft_key = store.active_composer_draft_key();
        let block = format_manual_thread_excerpt_block(
            &remote_ref.title,
            &remote_ref.canonical_uri(),
            &snippet,
            truncated,
        );
        assert!(block.contains("thread://wb-office-01/rthr-42"));
        let p_remote = store.set_draft_text(
            remote_draft_key.as_deref(),
            append_excerpt_to_draft_text("", &block),
        );
        assert_eq!(p_remote.version, 1);
        assert!(p_remote.text.contains("24.1 MiB"));
    }
}
