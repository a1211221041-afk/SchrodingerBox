pub mod appearance;
pub mod background;
pub mod engines;
pub mod monitor;
pub mod peers;
pub mod workspaces;

use gpui::{Context, IntoElement, ParentElement, Styled, Window, div, px};

use crate::settings::{SettingsSection, SettingsWindow};
use crate::theme::GpuiTheme;

pub fn render_active_page(
    section: SettingsSection,
    theme: &GpuiTheme,
    window_view: &SettingsWindow,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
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
        SettingsSection::Peers => {
            peers::render_page(theme, window_view, window, cx).into_any_element()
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
                .text_size(px(theme.typo.ui_sm_size))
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
        .p(px(14.))
        .flex()
        .flex_col()
        .gap(px(10.))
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
    label: impl Into<gpui::SharedString>,
    value: impl Into<gpui::SharedString>,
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
