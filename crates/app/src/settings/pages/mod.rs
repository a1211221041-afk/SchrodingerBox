pub mod appearance;
pub mod archived;
pub mod background;
pub mod engines;
pub mod monitor;
pub mod peers;
pub mod usage;
pub mod workspaces;

use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, SharedString,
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
    let header = render_page_header(theme, section);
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
        .gap(px(16.))
        .when(pinned_usage, |page| page.flex_1().min_h(px(0.)))
        .when(section == SettingsSection::Usage && !pinned_usage, |page| {
            page.flex_shrink_0()
        })
        .child(header)
        .child(body)
}

fn render_page_header(theme: &GpuiTheme, section: SettingsSection) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap(px(4.))
        .pb(px(12.))
        .border_b_1()
        .border_color(theme.line)
        .child(
            div()
                .text_size(px(16.))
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
        )
}

pub(super) fn render_section_card(theme: &GpuiTheme, title: &'static str) -> gpui::Div {
    div()
        .w_full()
        .rounded(theme.r_shell)
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line)
        .p(theme.space_card_pad)
        .flex()
        .flex_col()
        .gap(theme.space_row_gap)
        .child(
            div()
                .text_size(px(theme.typo.ui_sm_size))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .child(title),
        )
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
        .rounded(theme.r_control)
        .cursor_pointer()
        .bg(if selected { theme.active } else { theme.inset })
        .border_1()
        .border_color(if selected {
            theme.brand
        } else {
            theme.line
        })
        .hover(|s| s.bg(theme.hover))
        .active(|s| s.bg(theme.active))
        .flex()
        .items_center()
        .justify_center()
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
