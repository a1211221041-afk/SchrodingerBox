//! Unified composer card shared by the centered empty state and the bottom floating dock.
//!
//! Keeps identical radius (`r-xl = 22 DIP`), hairline border, opaque L2 floating surface,
//! focus border highlight, action row, and teal send button so sending from empty state
//! lands seamlessly in the bottom floating dock position.

use gpui::{
    Context, Entity, Focusable as _, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::{Textarea, TextareaState};
use gpui_kit_assets::IconName;

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;

/// Visual placement of the shared composer card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerPlacement {
    /// Centered hero composer inside the new-thread empty state.
    CenteredEmpty,
    /// Bottom floating dock inside an active thread sheet.
    BottomDock,
}

/// Parameters for rendering the unified composer card.
pub struct ComposerCardProps<'a> {
    pub placement: ComposerPlacement,
    pub textarea: &'a Entity<TextareaState>,
    pub can_send: bool,
    pub workspace_name: &'a str,
    pub harness_label: &'a str,
    pub status_left: String,
    pub status_right: String,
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
    let send_bg = if props.can_send {
        theme.brand
    } else {
        theme.raised
    };
    let send_fg = if props.can_send {
        theme.brand_fg
    } else {
        theme.text_ghost
    };
    let send_btn_id = match props.placement {
        ComposerPlacement::CenteredEmpty => "btn-composer-send-empty",
        ComposerPlacement::BottomDock => "btn-composer-send-dock",
    };

    div()
        .w_full()
        .rounded(theme.r_xl)
        .bg(theme.floating)
        .border_1()
        .border_color(border_color)
        .shadow(theme.sh_md.clone())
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
                        .gap(px(8.))
                        // Harness + reasoning badge
                        .child(
                            div()
                                .px(px(9.))
                                .h(px(26.))
                                .rounded(theme.r_sm)
                                .bg(theme.inset)
                                .border_1()
                                .border_color(theme.line)
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.))
                                .child(
                                    svg()
                                        .path(IconName::Sparkles.path())
                                        .size(px(12.))
                                        .text_color(theme.accent_ink),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text_muted)
                                        .child(format!("{} · high", props.harness_label)),
                                ),
                        )
                        // Active workspace pill (especially helpful in centered empty state)
                        .when(props.placement == ComposerPlacement::CenteredEmpty, |row| {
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
                                    .child(
                                        svg()
                                            .path(IconName::Folder.path())
                                            .size(px(12.))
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
                        })
                        .child(div().flex_1())
                        // Shortcut hint
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .child("Enter 发送 · Shift+Enter 换行"),
                        )
                        // Primary teal send button ("需要你" / primary send action)
                        .child(
                            div()
                                .id(send_btn_id)
                                .w(px(32.))
                                .h(px(32.))
                                .rounded(theme.r_md)
                                .bg(send_bg)
                                .border_1()
                                .border_color(if props.can_send {
                                    theme.brand
                                } else {
                                    theme.line
                                })
                                .flex()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .when(props.can_send, |btn| {
                                    btn.cursor_pointer()
                                        .hover(|s| s.opacity(0.9))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.submit_composer(window, cx);
                                        }))
                                })
                                .child(
                                    svg()
                                        .path(IconName::ArrowUp.path())
                                        .size(px(15.))
                                        .text_color(send_fg),
                                ),
                        ),
                ),
        )
        // Bottom status strip (11 DIP text_faint, Oryn placement & typography)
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
}
