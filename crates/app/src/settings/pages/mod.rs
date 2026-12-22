pub mod appearance;
pub mod archived;
pub mod background;
pub mod engines;
pub mod monitor;
pub mod peers;
pub mod usage;
pub mod workspaces;

use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement as _, Styled, Window, div, prelude::FluentBuilder as _, px,
};

use crate::settings::{SettingsSection, SettingsWindow};
use crate::theme::GpuiTheme;

pub fn render_active_page(
    section: SettingsSection,
    theme: &GpuiTheme,
    window_view: &SettingsWindow,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let pinned_usage = section == SettingsSection::Usage && usage::pinned(window);
    let header_actions = match section {
        SettingsSection::Archived => Some(archived::render_header_actions(theme, window_view, cx)),
        _ => None,
    };
    let header = render_page_header(theme, section, header_actions);
    let body = match section {
        SettingsSection::Appearance => {
            appearance::render_page(theme, window_view, window, cx).into_any_element()
        }
        SettingsSection::Engines => {
            engines::render_page(theme, window_view, window, cx).into_any_element()
        }
        SettingsSection::Background => {
            background::render_page(theme, window_view, window, cx).into_any_element()
        }
        SettingsSection::Workspaces => {
            workspaces::render_page(theme, window_view, window, cx).into_any_element()
        }
        SettingsSection::Archived => {
            archived::render_page(theme, window_view, window, cx).into_any_element()
        }
        SettingsSection::Peers => {
            peers::render_page(theme, window_view, window, cx).into_any_element()
        }
        SettingsSection::Usage => {
            usage::render_page(theme, window_view, window, cx).into_any_element()
        }
        SettingsSection::Monitor => {
            monitor::render_page(theme, window_view, window, cx).into_any_element()
        }
    };

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(18.))
        .when(pinned_usage, |page| page.flex_1().min_h(px(0.)))
        .when(section == SettingsSection::Usage && !pinned_usage, |page| {
            page.flex_shrink_0()
        })
        .child(header)
        .child(body)
}

fn render_page_header(
    theme: &GpuiTheme,
    section: SettingsSection,
    actions: Option<AnyElement>,
) -> impl IntoElement {
    div()
        .w_full()
        .pb(px(14.))
        .border_b_1()
        .border_color(theme.line)
        .flex()
        .flex_row()
        .items_end()
        .justify_between()
        .gap(px(16.))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap(px(3.))
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .text_size(theme.fonts.micro_label())
                        .text_color(theme.text_faint)
                        .child(format!(
                            "设置 / {} / {}",
                            section.group().label(),
                            section.key()
                        )),
                )
                .child(
                    div()
                        .text_size(px(17.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child(section.label()),
                )
                .child(
                    div()
                        .text_size(px(if section == SettingsSection::Usage {
                            theme.typo.ui_size.max(15.)
                        } else {
                            theme.typo.ui_sm_size
                        }))
                        .text_color(theme.text_muted)
                        .child(section.subtitle()),
                ),
        )
        .when_some(actions, |header, act| {
            header.child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(act),
            )
        })
}

/// Scheme A (Linear / Zed Precision Inspector) hairline section container.
///
/// Removes heavy boxed card frames in favor of crisp monospace section headings and `1px` hairlines.
pub(super) fn render_inspector_section(
    theme: &GpuiTheme,
    title: &'static str,
    description: Option<&str>,
) -> gpui::Div {
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(0.))
        .child(
            div()
                .w_full()
                .pb(px(8.))
                .border_b_1()
                .border_color(theme.line)
                .flex()
                .flex_row()
                .items_baseline()
                .justify_between()
                .gap(px(10.))
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child(title),
                )
                .when_some(
                    description.filter(|d| !d.trim().is_empty()),
                    |head, desc| {
                        head.child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .truncate()
                                .child(desc.to_string()),
                        )
                    },
                ),
        )
}

/// Scheme A Swiss-grid two-column hairline form row (`260px` description column + right control column).
pub(super) fn render_inspector_row(
    theme: &GpuiTheme,
    label: impl Into<SharedString>,
    description: Option<SharedString>,
    control: impl IntoElement,
    is_last: bool,
) -> gpui::Div {
    div()
        .w_full()
        .py(px(11.))
        .when(!is_last, |row| row.border_b_1().border_color(theme.line))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(20.))
        .child(
            div()
                .w(px(260.))
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child(label.into()),
                )
                .when_some(description, |col, desc| {
                    col.child(
                        div()
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_faint)
                            .child(desc),
                    )
                }),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(8.))
                .child(control),
        )
}

/// Hairline-only section container replacing the legacy boxed card shell across all Settings pages.
pub(super) fn render_section_card(theme: &GpuiTheme, title: &'static str) -> gpui::Div {
    div()
        .w_full()
        .pt(px(2.))
        .pb(px(6.))
        .flex()
        .flex_col()
        .gap(theme.space_row_gap)
        .child(
            div()
                .w_full()
                .pb(px(8.))
                .border_b_1()
                .border_color(theme.line)
                .font(theme.fonts.mono_font.clone())
                .text_size(px(theme.typo.caption_size))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .child(title),
        )
}

/// Recessed hairline sub-panel used sparingly for live previews or status banners in Scheme A.
pub(super) fn render_hairline_panel(theme: &GpuiTheme) -> gpui::Div {
    div()
        .w_full()
        .rounded(theme.r_control)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .p(px(12.))
        .flex()
        .flex_col()
        .gap(px(8.))
}

/// Compact segmented control tray (`.seg` in Scheme A).
pub(super) fn render_segmented_tray(theme: &GpuiTheme) -> gpui::Div {
    div()
        .p(px(2.))
        .rounded(theme.r_control)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(2.))
}

pub(super) fn render_kv_row(
    theme: &GpuiTheme,
    label: impl Into<SharedString>,
    value: impl Into<SharedString>,
    mono: bool,
) -> impl IntoElement {
    let val_el = div()
        .text_size(px(theme.typo.caption_size))
        .text_color(theme.text_muted)
        .truncate()
        .child(value.into());

    div()
        .py(px(6.))
        .border_b_1()
        .border_color(theme.line.opacity(0.65))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.))
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_faint)
                .flex_shrink_0()
                .child(label.into()),
        )
        .child(if mono {
            val_el
                .font(theme.fonts.mono_font.clone())
                .font_features(theme.tabular_nums())
        } else {
            val_el
        })
}

pub(super) fn render_field_label(theme: &GpuiTheme, text: &'static str) -> impl IntoElement {
    div()
        .text_size(px(theme.typo.caption_size))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(theme.text_muted)
        .child(text)
}

pub(super) fn render_choice_pill(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    selected: bool,
    theme: &GpuiTheme,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(theme.space_control_h)
        .px(px(10.))
        .rounded(theme.r_chip)
        .cursor_pointer()
        .bg(if selected { theme.active } else { theme.inset })
        .border_1()
        .border_color(if selected {
            theme.line_strong
        } else {
            theme.line
        })
        .hover(|s| s.bg(theme.hover))
        .active(|s| s.bg(theme.active))
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(6.))
        .when(selected, |pill| {
            pill.child(
                div()
                    .w(px(5.))
                    .h(px(5.))
                    .rounded_full()
                    .bg(theme.brand)
                    .flex_shrink_0(),
            )
        })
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
                .child(label.into()),
        )
}
