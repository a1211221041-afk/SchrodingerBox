use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement, Styled,
    Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::Sizable as _;
use gpui_component::input::Input;

use crate::settings::SettingsWindow;
use crate::theme::GpuiTheme;

use super::{render_kv_row, render_section_card};

pub fn render_page(
    theme: &GpuiTheme,
    window_view: &SettingsWindow,
    _window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let snap = window_view.snapshot();
    let relay_input = window_view.relay_url_input();
    let pairing_input = window_view.pairing_code_input();
    let relay_dirty = window_view.relay_url_guard().is_dirty();
    let relay_saving = window_view.relay_url_guard().has_pending_submit();

    let host_id = snap
        .local_host_identity
        .as_ref()
        .map(|h| h.host_id.as_str())
        .unwrap_or("未初始化（回放或启动中）");

    let mut peers_card = render_section_card(theme, "已配对远程主机")
        .child(render_kv_row(
            theme,
            "已配对数量",
            format!("{} 台", snap.paired_peers.len()),
            true,
        ));

    if snap.paired_peers.is_empty() {
        peers_card = peers_card.child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_faint)
                .child("暂无已配对主机。完整配对码签发与 mTLS 指纹管理将在阶段 3（WO-068）迁入。"),
        );
    } else {
        for (idx, peer) in snap.paired_peers.iter().enumerate() {
            let peer_id = peer.host_id.clone();
            let status_text = if peer.revoked { "已吊销" } else { "已配对" };
            peers_card = peers_card.child(
                div()
                    .p(px(10.))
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
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .truncate()
                                    .child(format!("{} · {}", peer.display_name, status_text)),
                            )
                            .child(
                                div()
                                    .font(theme.fonts.mono_font.clone())
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_faint)
                                    .truncate()
                                    .child(peer.host_id.clone()),
                            ),
                    )
                    .child(
                        div()
                            .id(("settings-unpair-peer", idx))
                            .px(px(10.))
                            .h(px(26.))
                            .rounded(theme.r_control)
                            .cursor_pointer()
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line_strong)
                            .hover(|s| s.bg(theme.close_hover_bg()).border_color(theme.bad))
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_shrink_0()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.unpair_peer(peer_id.clone(), window, cx);
                            }))
                            .child(
                                div()
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.bad)
                                    .child("解除配对"),
                            ),
                    ),
            );
        }
    }

    div()
        .flex()
        .flex_col()
        .gap(px(14.))
        .child(
            render_section_card(theme, "本机身份与 Relay 通道")
                .child(render_kv_row(theme, "本机 Host ID", host_id.to_string(), true))
                .child(render_kv_row(
                    theme,
                    "mTLS 监听地址",
                    snap.peer_server_listen_addr
                        .clone()
                        .unwrap_or_else(|| "未启动".to_string()),
                    true,
                ))
                .child(render_kv_row(
                    theme,
                    "共享白名单工作区",
                    format!(
                        "{} / {} 已开放",
                        snap.shared_workspaces.iter().filter(|w| w.enabled).count(),
                        snap.shared_workspaces.len()
                    ),
                    true,
                ))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(div().flex_1().child(Input::new(relay_input).small()))
                        .child(
                            div()
                                .id("settings-save-relay-url")
                                .px(px(10.))
                                .h(px(28.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .bg(theme.ink)
                                .hover(|s| s.opacity(0.9))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.save_relay_url(window, cx);
                                }))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.ink_fg)
                                        .child(if relay_saving {
                                            "保存中…"
                                        } else if relay_dirty {
                                            "保存*"
                                        } else {
                                            "保存"
                                        }),
                                ),
                        ),
                )
                .when_some(snap.peer_relay_status_message.clone(), |card, msg| {
                    card.child(render_kv_row(
                        theme,
                        if snap.peer_relay_connected {
                            "Relay 已连接"
                        } else {
                            "Relay 状态"
                        },
                        msg,
                        false,
                    ))
                }),
        )
        .child(
            render_section_card(theme, "消费配对码（独立设置窗输入控件）")
                .child(Input::new(pairing_input).small()),
        )
        .child(peers_card)
}
