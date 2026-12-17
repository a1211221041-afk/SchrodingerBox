use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, SharedString, StatefulInteractiveElement,
    Styled, Window, div, prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::Input;
use gpui_kit_assets::IconName;
use workbench_core::model::PeerConnectionStatus;
use workbench_core::peer::IssuedPairingCode;
use workbench_core::store::unix_epoch_ms;
use workbench_core::theme::SignalPriority;

use crate::settings::{SettingsSection, SettingsWindow};
use crate::sidebar::peer_panel::{
    format_pairing_countdown, format_short_fingerprint, render_peer_status_dot,
    render_transport_badge, small_copy_button,
};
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
    let copied_key = window_view.copied_key();
    let issued_code = window_view.issued_pairing_code();
    let generate_expanded = window_view.is_generate_pairing_expanded();
    let consume_expanded = window_view.is_consume_pairing_expanded();
    let has_code_input = !pairing_input.read(cx).value().trim().is_empty();
    let tailnet_ips = window_view.tailnet_ips();
    let tailnet_probing = window_view.is_tailnet_probing();
    let tailnet_probed_once = window_view.tailnet_probed_once();

    div()
        .flex()
        .flex_col()
        .gap(px(14.))
        .child(render_local_identity_and_tailscale_card(
            theme,
            snap.local_host_identity.as_ref(),
            snap.peer_server_listen_addr.as_deref(),
            tailnet_ips,
            tailnet_probing,
            tailnet_probed_once,
            copied_key,
            cx,
        ))
        .child(render_pairing_actions_card(
            theme,
            generate_expanded,
            consume_expanded,
            issued_code,
            pairing_input,
            has_code_input,
            copied_key,
            cx,
        ))
        .child(render_relay_card(
            theme,
            snap.peer_relay_url.as_deref(),
            snap.peer_relay_connected,
            snap.peer_relay_status_message.as_deref(),
            relay_input,
            relay_dirty,
            relay_saving,
            window_view.peer_lock_progress(crate::theme::motion::PeerLockFeedbackState::RELAY_KEY),
            cx,
        ))
        .child(render_paired_peers_card(theme, snap, window_view, cx))
        .child(render_shared_summary_card(theme, snap, cx))
}

#[allow(clippy::too_many_arguments)]
fn render_local_identity_and_tailscale_card(
    theme: &GpuiTheme,
    identity: Option<&workbench_core::peer::HostIdentitySummary>,
    listen_addr: Option<&str>,
    tailnet_ips: &[String],
    tailnet_probing: bool,
    tailnet_probed_once: bool,
    copied_key: Option<&str>,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let host_id = identity
        .map(|h| h.host_id.clone())
        .unwrap_or_else(|| "未初始化（回放或启动中）".to_string());
    let full_fp = identity.map(|h| h.cert_sha256.clone()).unwrap_or_default();
    let short_fp = if full_fp.is_empty() {
        "-".to_string()
    } else {
        format_short_fingerprint(&full_fp)
    };
    let tailscale_status = if tailnet_probing {
        "正在检测本机 Tailnet 接口…".to_string()
    } else if !tailnet_ips.is_empty() {
        format!("已检测到 Tailnet IP：{}", tailnet_ips.join(", "))
    } else if tailnet_probed_once {
        "未检测到活跃 Tailscale 接口（仅可走 Relay 或回环测试）".to_string()
    } else {
        "尚未检测".to_string()
    };

    let host_copied = copied_key == Some("settings-peer-host-id");
    let fp_copied = copied_key == Some("settings-peer-cert-fp");
    let copy_host = host_id.clone();
    let copy_fp = full_fp.clone();

    let (ts_sig, ts_pill_label) = if tailnet_probing {
        (theme.signal(SignalPriority::Pending), "检测中")
    } else if !tailnet_ips.is_empty() {
        (theme.signal(SignalPriority::Idle), "Tailnet 就绪")
    } else {
        (theme.signal(SignalPriority::Error), "未就绪")
    };

    render_section_card(theme, "本机身份与 Tailscale 状态")
        // Host ID row + copy
        .child(
            div()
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
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(12.))
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .flex_shrink_0()
                                .child("本机 Host ID"),
                        )
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text)
                                .truncate()
                                .child(host_id),
                        ),
                )
                .when(identity.is_some(), |row| {
                    row.child(small_copy_button(
                        "settings-btn-copy-host-id",
                        host_copied,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.copy_text_to_clipboard(
                                "settings-peer-host-id".into(),
                                copy_host.clone(),
                                cx,
                            );
                        }),
                    ))
                }),
        )
        // Cert fingerprint row + copy
        .child(
            div()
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
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(12.))
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .flex_shrink_0()
                                .child("TLS 证书指纹"),
                        )
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_muted)
                                .truncate()
                                .child(short_fp),
                        ),
                )
                .when(!full_fp.is_empty(), |row| {
                    row.child(small_copy_button(
                        "settings-btn-copy-cert-fp",
                        fp_copied,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.copy_text_to_clipboard(
                                "settings-peer-cert-fp".into(),
                                copy_fp.clone(),
                                cx,
                            );
                        }),
                    ))
                }),
        )
        .child(render_kv_row(
            theme,
            "mTLS 监听地址",
            listen_addr.unwrap_or("按需监听（Tailnet）"),
            true,
        ))
        .child(
            div()
                .pt(px(4.))
                .border_t_1()
                .border_color(theme.line.opacity(0.6))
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
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .w(px(6.5))
                                .h(px(6.5))
                                .rounded_full()
                                .bg(ts_sig.dot)
                                .flex_shrink_0(),
                        )
                        .child(
                            div()
                                .px(px(6.))
                                .h(px(24.))
                                .rounded(theme.r_chip)
                                .bg(ts_sig.bg)
                                .border_1()
                                .border_color(ts_sig.border)
                                .flex()
                                .items_center()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(ts_sig.ink)
                                        .child(ts_pill_label),
                                ),
                        )
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_muted)
                                .truncate()
                                .child(tailscale_status),
                        ),
                )
                .child(
                    div()
                        .id("settings-btn-refresh-tailnet")
                        .h(px(26.))
                        .px(px(8.))
                        .rounded(theme.r_chip)
                        .bg(theme.panel)
                        .border_1()
                        .border_color(theme.line)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .flex_shrink_0()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.probe_tailnet_status(cx);
                        }))
                        .child(
                            svg()
                                .path(IconName::RotateCcw.path())
                                .size(px(10.))
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_muted)
                                .child("刷新状态"),
                        ),
                ),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_pairing_actions_card(
    theme: &GpuiTheme,
    generate_expanded: bool,
    consume_expanded: bool,
    issued_code: Option<&IssuedPairingCode>,
    pairing_input: &gpui::Entity<gpui_component::input::InputState>,
    has_code_input: bool,
    copied_key: Option<&str>,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let now_ms = unix_epoch_ms();
    let code_copied = copied_key == Some("settings-peer-issued-code");

    render_section_card(theme, "一次性配对码（按需展开）")
        // Collapsible 1: Generate pairing code (collapsed by default)
        .child(
            div()
                .rounded(theme.r_control)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line)
                .p(px(10.))
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .id("settings-toggle-generate-pairing")
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_generate_pairing_expanded(cx);
                        }))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    svg()
                                        .path(if generate_expanded {
                                            IconName::ChevronDown.path()
                                        } else {
                                            IconName::ChevronRight.path()
                                        })
                                        .size(px(13.))
                                        .text_color(theme.text_muted),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .child("生成配对码"),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .child(if generate_expanded { "收起" } else { "展开签发" }),
                        ),
                )
                .when(generate_expanded, |box_col| {
                    box_col
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .id("settings-btn-generate-pairing-code")
                                        .h(px(28.))
                                        .px(px(10.))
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
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.generate_pairing_code(cx);
                                        }))
                                        .child(
                                            svg()
                                                .path(IconName::Sparkles.path())
                                                .size(px(12.))
                                                .text_color(theme.text),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.caption_size))
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(theme.text)
                                                .child(if issued_code.is_some() {
                                                    "重新生成配对码"
                                                } else {
                                                    "生成一次性配对码"
                                                }),
                                        ),
                                )
                                .when_some(issued_code, |row, code| {
                                    let (countdown, expired) = format_pairing_countdown(
                                        code.payload.expires_at_ms,
                                        now_ms,
                                    );
                                    row.child(
                                        div()
                                            .font_features(theme.tabular_nums())
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(if expired {
                                                theme.signal_error_ink
                                            } else {
                                                theme.text_muted
                                            })
                                            .child(countdown),
                                    )
                                }),
                        )
                        .when_some(issued_code, |col, issued| {
                            let full_code = issued.code.clone();
                            let preview = if full_code.len() > 60 {
                                format!(
                                    "{}…{}",
                                    &full_code[..38],
                                    &full_code[full_code.len() - 14..]
                                )
                            } else {
                                full_code.clone()
                            };
                            col.child(
                                div()
                                    .px(px(9.))
                                    .py(px(7.))
                                    .rounded(theme.r_control)
                                    .bg(theme.panel)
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
                                            .text_color(theme.text)
                                            .truncate()
                                            .child(preview),
                                    )
                                    .child(small_copy_button(
                                        "settings-btn-copy-pairing-code",
                                        code_copied,
                                        theme,
                                        cx.listener(move |this, _, _, cx| {
                                            this.copy_text_to_clipboard(
                                                "settings-peer-issued-code".into(),
                                                full_code.clone(),
                                                cx,
                                            );
                                        }),
                                    )),
                            )
                        })
                }),
        )
        // Collapsible 2: Input remote pairing code (collapsed by default)
        .child(
            div()
                .rounded(theme.r_control)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line)
                .p(px(10.))
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .id("settings-toggle-consume-pairing")
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_consume_pairing_expanded(cx);
                        }))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    svg()
                                        .path(if consume_expanded {
                                            IconName::ChevronDown.path()
                                        } else {
                                            IconName::ChevronRight.path()
                                        })
                                        .size(px(13.))
                                        .text_color(theme.text_muted),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .child("输入配对码"),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .child(if consume_expanded { "收起" } else { "展开粘贴" }),
                        ),
                )
                .when(consume_expanded, |box_col| {
                    box_col.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .child(
                                        Input::new(pairing_input)
                                            .text_size(px(theme.typo.ui_size)),
                                    ),
                            )
                            .child(
                                div()
                                    .id("settings-btn-submit-pairing-code")
                                    .h(px(28.))
                                    .px(px(12.))
                                    .rounded(theme.r_control)
                                    .bg(if has_code_input {
                                        theme.ink
                                    } else {
                                        theme.panel
                                    })
                                    .border_1()
                                    .border_color(if has_code_input {
                                        theme.ink
                                    } else {
                                        theme.line
                                    })
                                    .when(has_code_input, |btn| {
                                        btn.cursor_pointer()
                                            .hover(|s| s.opacity(0.9))
                                            .active(|s| s.bg(theme.press_ink_bg()))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.submit_pairing_code(window, cx);
                                            }))
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .flex_shrink_0()
                                    .child(
                                        div()
                                            .text_size(px(theme.typo.caption_size))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(if has_code_input {
                                                theme.ink_fg
                                            } else {
                                                theme.text_ghost
                                            })
                                            .child("配对"),
                                    ),
                            ),
                    )
                }),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_relay_card(
    theme: &GpuiTheme,
    relay_url: Option<&str>,
    relay_connected: bool,
    relay_status_message: Option<&str>,
    relay_input: &gpui::Entity<gpui_component::input::InputState>,
    relay_dirty: bool,
    relay_saving: bool,
    lock_progress: Option<f32>,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let has_configured = relay_url.is_some_and(|u| !u.trim().is_empty());
    let (badge_bg, badge_border, badge_fg, badge_label) = if let Some(p) = lock_progress {
        let sig = theme.signal(SignalPriority::Success);
        let boost = (1.0 - p) * 0.16;
        (
            theme.signal_success.opacity(0.16 + boost),
            sig.dot,
            sig.ink,
            "Relay 已锁定",
        )
    } else if relay_connected {
        let sig = theme.signal(SignalPriority::Idle);
        (sig.bg, sig.border, sig.ink, "Relay 已连接")
    } else if has_configured {
        let msg = relay_status_message.unwrap_or("Relay 连接中…");
        let is_connecting = msg.contains("连接中");
        let sig = theme.signal(if is_connecting {
            SignalPriority::Pending
        } else {
            SignalPriority::Error
        });
        (sig.bg, sig.border, sig.ink, msg)
    } else {
        (theme.inset, theme.line, theme.text_faint, "未配置 Relay")
    };

    render_section_card(theme, "云端 Relay 穿透（出站 443 WSS · 端到端 mTLS）")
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
                        .child("Tailscale/直连不可达时自动回退至 Relay 隧道；留空保存可关闭。"),
                )
                .child(
                    div()
                        .id("settings-relay-status-badge")
                        .min_w(px(136.))
                        .h(px(26.))
                        .px(px(6.))
                        .rounded(theme.r_chip)
                        .bg(badge_bg)
                        .border_1()
                        .border_color(badge_border)
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(badge_fg)
                                .truncate()
                                .child(badge_label.to_string()),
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
                        .flex_1()
                        .min_w(px(0.))
                        .child(Input::new(relay_input).text_size(px(theme.typo.ui_size))),
                )
                .child(
                    div()
                        .id("settings-save-relay-url")
                        .px(px(12.))
                        .h(px(28.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .bg(theme.ink)
                        .hover(|s| s.opacity(0.9))
                        .active(|s| s.bg(theme.press_ink_bg()))
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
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
}

fn render_paired_peers_card(
    theme: &GpuiTheme,
    snap: &crate::settings::SettingsSnapshot,
    window_view: &SettingsWindow,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let mut peers_card = render_section_card(theme, "已配对远程主机").child(render_kv_row(
        theme,
        "已配对数量",
        format!("{} 台", snap.paired_peers.len()),
        true,
    ));

    if snap.paired_peers.is_empty() {
        peers_card = peers_card.child(
            div()
                .px(px(10.))
                .py(px(10.))
                .rounded(theme.r_control)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line)
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_faint)
                .child("暂无已配对主机。展开上方「输入配对码」粘贴对端 wbpair1: 配对码即可建立双向 mTLS 信任。"),
        );
        return peers_card;
    }

    for (idx, peer) in snap.paired_peers.iter().enumerate() {
        let status = snap.peer_status_for(peer);
        let peer_state = snap.peer_statuses.get(&peer.host_id);
        let transport = peer_state.and_then(|s| s.transport).unwrap_or_else(|| {
            if peer
                .endpoints
                .iter()
                .any(|ep| !ep.trim().is_empty())
            {
                workbench_core::model::PeerTransportKind::TailscaleDirect
            } else {
                workbench_core::model::PeerTransportKind::Relay
            }
        });
        let last_error = snap.peer_last_error_for(&peer.host_id);
        let short_fp = format_short_fingerprint(&peer.cert_sha256);

        let host_refresh = peer.host_id.clone();
        let host_revoke = peer.host_id.clone();
        let host_unpair = peer.host_id.clone();
        let display_unpair = peer.display_name.clone();
        let next_revoked = !peer.revoked;

        let has_error_state = matches!(
            status,
            PeerConnectionStatus::Offline | PeerConnectionStatus::Revoked
        ) || last_error.is_some();
        let lock_progress = window_view.peer_lock_progress(&peer.host_id);

        peers_card = peers_card.child(
            div()
                .id(SharedString::from(format!("settings-peer-row-{idx}")))
                .p(px(10.))
                .rounded(theme.r_control)
                .bg(theme.inset)
                .when(has_error_state, |row| {
                    row.border_2().border_color(theme.signal_error)
                })
                .when(!has_error_state, |row| {
                    row.border_1().border_color(theme.line)
                })
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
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
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .child(render_peer_status_dot(theme, status))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .truncate()
                                        .child(peer.display_name.clone()),
                                )
                                .child(render_transport_badge(theme, transport))
                                .child(render_fixed_peer_status_badge(
                                    theme,
                                    idx,
                                    status,
                                    lock_progress,
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.))
                                .flex_shrink_0()
                                .when(!peer.revoked, |actions| {
                                    actions.child(
                                        div()
                                            .id(("settings-refresh-peer", idx))
                                            .h(px(28.))
                                            .px(px(8.))
                                            .rounded(theme.r_chip)
                                            .bg(theme.panel)
                                            .border_1()
                                            .border_color(theme.line_strong)
                                            .cursor_pointer()
                                            .hover(|s| s.bg(theme.hover))
                                            .active(|s| s.bg(theme.active))
                                            .flex()
                                            .items_center()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.refresh_peer_host(host_refresh.clone(), cx);
                                            }))
                                            .child(
                                                div()
                                                    .text_size(px(theme.typo.caption_size))
                                                    .text_color(theme.text)
                                                    .child("连接 / 刷新"),
                                            ),
                                    )
                                })
                                .child(
                                    div()
                                        .id(("settings-revoke-peer", idx))
                                        .min_w(px(crate::theme::MIN_DANGEROUS_HIT_SIZE))
                                        .h(px(crate::theme::MIN_DANGEROUS_HIT_SIZE))
                                        .px(px(10.))
                                        .rounded(theme.r_chip)
                                        .bg(theme.panel)
                                        .border_1()
                                        .border_color(if peer.revoked {
                                            theme.signal_idle.opacity(0.45)
                                        } else {
                                            theme.signal_pending.opacity(0.45)
                                        })
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .active(|s| s.bg(theme.active))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.set_paired_peer_revoked(
                                                host_revoke.clone(),
                                                next_revoked,
                                                cx,
                                            );
                                        }))
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.caption_size))
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(if peer.revoked {
                                                    theme.text
                                                } else {
                                                    theme.signal_pending_ink
                                                })
                                                .child(if peer.revoked { "恢复" } else { "吊销" }),
                                        ),
                                )
                                .child(
                                    div()
                                        .id(("settings-unpair-peer", idx))
                                        .min_w(px(crate::theme::MIN_DANGEROUS_HIT_SIZE))
                                        .h(px(crate::theme::MIN_DANGEROUS_HIT_SIZE))
                                        .px(px(10.))
                                        .rounded(theme.r_chip)
                                        .bg(theme.signal_error.opacity(0.12))
                                        .border_1()
                                        .border_color(theme.signal_error.opacity(0.42))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.signal_error.opacity(0.2)))
                                        .active(|s| s.bg(theme.press_danger_bg()))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.request_unpair_peer(
                                                host_unpair.clone(),
                                                display_unpair.clone(),
                                                cx,
                                            );
                                        }))
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.caption_size))
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(theme.signal_error_ink)
                                                .child("解除配对"),
                                        ),
                                ),
                        ),
                )
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .truncate()
                        .child(format!("{} · {}", peer.host_id, short_fp)),
                )
                .when_some(last_error.map(str::to_string), |col, err| {
                    col.child(
                        div()
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.signal_error_ink)
                            .truncate()
                            .child(format!("连接异常：{err}")),
                    )
                }),
        );
    }

    peers_card
}

fn render_shared_summary_card(
    theme: &GpuiTheme,
    snap: &crate::settings::SettingsSnapshot,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let enabled_records: Vec<_> = snap
        .shared_workspaces
        .iter()
        .filter(|w| w.enabled)
        .collect();
    let total_workspaces = snap.workspaces.len();

    let mut card = render_section_card(theme, "共享工作区白名单摘要").child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .child(
                div()
                    .font_features(theme.tabular_nums())
                    .text_size(px(theme.typo.caption_size))
                    .text_color(theme.text_muted)
                    .child(format!(
                        "已对配对主机开放 {} / {} 个本地项目（共享白名单在「工作区」页统一编辑）",
                        enabled_records.len(),
                        total_workspaces
                    )),
            )
            .child(
                div()
                    .id("settings-peers-manage-shared-workspaces")
                    .h(px(26.))
                    .px(px(10.))
                    .rounded(theme.r_control)
                    .bg(theme.panel)
                    .border_1()
                    .border_color(theme.line_strong)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover))
                    .active(|s| s.bg(theme.active))
                    .flex()
                    .items_center()
                    .flex_shrink_0()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.select_section(SettingsSection::Workspaces, window, cx);
                    }))
                    .child(
                        div()
                            .text_size(px(theme.typo.caption_size))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child("管理 →"),
                    ),
            ),
    );

    if enabled_records.is_empty() {
        card = card.child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_faint)
                .child("当前未开放任何共享工作区。点击「管理 →」前往工作区页按项目开启。"),
        );
    } else {
        for rec in enabled_records.iter().take(4) {
            let ws_name = snap
                .workspaces
                .iter()
                .find(|w| w.id == rec.project_id)
                .map(|w| w.name.as_str())
                .unwrap_or(rec.project_id.as_str());
            card = card.child(render_kv_row(
                theme,
                ws_name.to_string(),
                rec.shared_workspace_id.clone(),
                true,
            ));
        }
    }

    card
}

/// Fixed-width (`72 DIP`) host status badge in Settings `Peers` with optional 200ms short lock
/// confirmation feedback (`V4-13`), preventing any horizontal layout jitter.
fn render_fixed_peer_status_badge(
    theme: &GpuiTheme,
    idx: usize,
    status: PeerConnectionStatus,
    lock_progress: Option<f32>,
) -> impl IntoElement {
    let (bg, border, fg, label, locked) = if let Some(p) = lock_progress {
        let sig = theme.signal(SignalPriority::Success);
        let boost = (1.0 - p) * 0.16;
        (
            theme.signal_success.opacity(0.16 + boost),
            sig.dot,
            sig.ink,
            "已锁定",
            true,
        )
    } else {
        let priority = match status {
            PeerConnectionStatus::Offline | PeerConnectionStatus::Revoked => SignalPriority::Error,
            PeerConnectionStatus::Reconnecting => SignalPriority::Pending,
            PeerConnectionStatus::Online | PeerConnectionStatus::Idle => SignalPriority::Idle,
        };
        let sig = theme.signal(priority);
        (sig.bg, sig.border, sig.ink, status.label(), false)
    };

    div()
        .id(SharedString::from(format!("settings-peer-status-badge-{idx}")))
        .w(px(86.))
        .h(px(24.))
        .px(px(6.))
        .rounded(theme.r_chip)
        .bg(bg)
        .border_1()
        .border_color(border)
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(3.))
        .flex_shrink_0()
        .when(locked, |el| {
            el.child(
                svg()
                    .path(IconName::Check.path())
                    .size(px(10.))
                    .text_color(fg),
            )
        })
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(fg)
                .truncate()
                .child(label),
        )
}
