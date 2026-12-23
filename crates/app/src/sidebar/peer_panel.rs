//! Multi-host pairing, peer revocation/removal, and shared workspace whitelist management UI
//! (`M6-06`, hairline L2 modal & deterministic sidebar host-group state).

use std::collections::BTreeSet;

use gpui::{
    Context, Entity, Focusable as _, InteractiveElement, IntoElement, MouseButton, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder as _, px,
    svg,
};
use gpui_component::input::{Input, InputState};
use gpui_kit_assets::IconName;
use workbench_core::model::{
    PeerConnectionStatus, PeerTransportKind, WorkbenchStore,
};
use workbench_core::peer::{IssuedPairingCode, PairedPeerRecord, RemoteThreadSummary};
use workbench_core::theme::{SignalPriority, ThemeMode};

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;

/// Active host filter tab in the left sidebar (`WO-015`).
///
/// Defaults to `Local` so boot stays zero-prefetch and local-first. When a selected remote host
/// is removed or no remote hosts remain, callers reconcile back to `Local`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SidebarHostFilter {
    #[default]
    Local,
    Remote(String),
    All,
}

impl SidebarHostFilter {
    pub fn is_all(&self) -> bool {
        matches!(self, Self::All)
    }

    pub fn remote_host_id(&self) -> Option<&str> {
        match self {
            Self::Remote(host_id) => Some(host_id.as_str()),
            Self::Local | Self::All => None,
        }
    }
}

/// Resolves `filter` against the current `paired_peers` list, automatically falling back to
/// `SidebarHostFilter::Local` if no paired peers exist or if the selected remote host was removed.
pub fn resolve_sidebar_host_filter(
    filter: &SidebarHostFilter,
    paired_peers: &[PairedPeerRecord],
) -> SidebarHostFilter {
    if paired_peers.is_empty() {
        return SidebarHostFilter::Local;
    }
    match filter {
        SidebarHostFilter::Local => SidebarHostFilter::Local,
        SidebarHostFilter::All => SidebarHostFilter::All,
        SidebarHostFilter::Remote(host_id) => {
            if paired_peers.iter().any(|peer| peer.host_id == *host_id) {
                SidebarHostFilter::Remote(host_id.clone())
            } else {
                SidebarHostFilter::Local
            }
        }
    }
}

/// Number of distinct remote host accent slots in [`REMOTE_HOST_PALETTE_DARK`].
pub const REMOTE_HOST_PALETTE_LEN: usize = 6;

/// Distinct, readable dark-mode accent colors for paired remote hosts (Blue, Violet, Cyan,
/// Amber, Rose, Emerald).
const REMOTE_HOST_PALETTE_DARK: [u32; REMOTE_HOST_PALETTE_LEN] = [
    0x6cb6ff, // Blue
    0xb392f0, // Violet
    0x56d4dd, // Cyan
    0xf2b866, // Amber
    0xf48fb1, // Rose
    0x6ee7b7, // Emerald
];

/// Matching light-mode accent colors calibrated for contrast on light stone surfaces.
const REMOTE_HOST_PALETTE_LIGHT: [u32; REMOTE_HOST_PALETTE_LEN] = [
    0x2563eb, // Blue
    0x7c3aed, // Violet
    0x0891b2, // Cyan
    0xb45309, // Amber
    0xbe185d, // Rose
    0x059669, // Emerald
];

/// Deterministic FNV-1a base palette slot for a remote `host_id`.
pub fn remote_host_color_index(host_id: &str) -> usize {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in host_id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    (hash as usize) % REMOTE_HOST_PALETTE_LEN
}

/// Resolves a stable, collision-avoiding palette slot for `host_id` within `paired_peers`.
///
/// Guarantees that up to [`REMOTE_HOST_PALETTE_LEN`] paired remote hosts receive mutually distinct
/// colors while staying deterministic for the same host set and identical across top tabs,
/// workspace headers, and thread rows.
pub fn remote_host_color_index_for_peers(
    host_id: &str,
    paired_peers: &[PairedPeerRecord],
) -> usize {
    let mut used = [false; REMOTE_HOST_PALETTE_LEN];
    for peer in paired_peers {
        let base = remote_host_color_index(&peer.host_id);
        let slot = (0..REMOTE_HOST_PALETTE_LEN)
            .map(|offset| (base + offset) % REMOTE_HOST_PALETTE_LEN)
            .find(|&candidate| !used[candidate])
            .unwrap_or(base);
        used[slot] = true;
        if peer.host_id == host_id {
            return slot;
        }
    }
    remote_host_color_index(host_id)
}

/// Returns the theme-calibrated accent color for a remote host dot & badge.
pub fn remote_host_accent_color(
    host_id: &str,
    paired_peers: &[PairedPeerRecord],
    mode: ThemeMode,
) -> gpui::Hsla {
    let slot = remote_host_color_index_for_peers(host_id, paired_peers);
    let hex = match mode {
        ThemeMode::Dark => REMOTE_HOST_PALETTE_DARK[slot],
        ThemeMode::Light => REMOTE_HOST_PALETTE_LIGHT[slot],
    };
    gpui::Hsla::from(gpui::rgb(hex))
}

/// One tab entry in the sidebar top host switcher bar (`WO-015`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarHostTabItem {
    pub filter: SidebarHostFilter,
    pub label: String,
    pub full_label: String,
    pub selected: bool,
    pub color_index: Option<usize>,
    pub peer_status: Option<PeerConnectionStatus>,
    pub transport: Option<PeerTransportKind>,
    pub revoked: bool,
}

/// Builds the ordered top host switcher tabs when paired remote hosts exist (`WO-015`).
///
/// - Returns an empty `Vec` when `store.paired_peers` is empty (bar stays hidden).
/// - Otherwise strictly orders tabs as: **`本机`** -> **`远程1` .. `远程N`** -> **`全部`**.
pub fn build_sidebar_host_tabs(
    store: &WorkbenchStore,
    active_filter: &SidebarHostFilter,
) -> Vec<SidebarHostTabItem> {
    if store.paired_peers.is_empty() {
        return Vec::new();
    }
    let resolved = resolve_sidebar_host_filter(active_filter, &store.paired_peers);
    let mut tabs = Vec::with_capacity(store.paired_peers.len() + 2);

    tabs.push(SidebarHostTabItem {
        filter: SidebarHostFilter::Local,
        label: "本机".to_string(),
        full_label: "本机".to_string(),
        selected: resolved == SidebarHostFilter::Local,
        color_index: None,
        peer_status: None,
        transport: None,
        revoked: false,
    });

    for peer in &store.paired_peers {
        let filter = SidebarHostFilter::Remote(peer.host_id.clone());
        let status = store.peer_connection_status(peer);
        let transport = store.peer_transport_kind(peer);
        let color_index = remote_host_color_index_for_peers(&peer.host_id, &store.paired_peers);
        tabs.push(SidebarHostTabItem {
            selected: resolved == filter,
            filter,
            label: format_short_host_tag(&peer.display_name),
            full_label: peer.display_name.clone(),
            color_index: Some(color_index),
            peer_status: Some(status),
            transport: Some(transport),
            revoked: peer.revoked,
        });
    }

    tabs.push(SidebarHostTabItem {
        filter: SidebarHostFilter::All,
        label: "全部".to_string(),
        full_label: "全部主机".to_string(),
        selected: resolved == SidebarHostFilter::All,
        color_index: None,
        peer_status: None,
        transport: None,
        revoked: false,
    });

    tabs
}

/// Deterministic left-sidebar host-group expand/collapse state (`M6-06`).
///
/// Guarantees:
/// - Local host group defaults to expanded (`local_collapsed = false`).
/// - All paired remote host groups default to collapsed (`expanded_remote_hosts` empty at boot),
///   so zero remote history is ever prefetched on startup.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerHostGroupState {
    pub local_collapsed: bool,
    pub expanded_remote_hosts: BTreeSet<String>,
    /// Last verified successful sync time label (HH:MM) per host ID (`005` / B3).
    pub last_success_at: std::collections::BTreeMap<String, String>,
}

impl PeerHostGroupState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_host_success(&mut self, host_id: &str, time_label: String) {
        self.last_success_at.insert(host_id.to_string(), time_label);
    }

    pub fn last_success_label(&self, host_id: &str) -> Option<&str> {
        self.last_success_at.get(host_id).map(String::as_str)
    }

    pub fn clear_host(&mut self, host_id: &str) {
        self.expanded_remote_hosts.remove(host_id);
        self.last_success_at.remove(host_id);
    }

    pub fn is_remote_expanded(&self, host_id: &str) -> bool {
        self.expanded_remote_hosts.contains(host_id)
    }

    pub fn toggle_local(&mut self) -> bool {
        self.local_collapsed = !self.local_collapsed;
        !self.local_collapsed
    }

    /// Toggles expansion for remote `host_id`. Returns `true` iff the host transitioned from
    /// collapsed -> expanded (caller should trigger on-demand `LoadRemoteHostThreads`).
    pub fn toggle_remote_host(&mut self, host_id: &str) -> bool {
        if self.expanded_remote_hosts.remove(host_id) {
            false
        } else {
            self.expanded_remote_hosts.insert(host_id.to_string());
            true
        }
    }

    /// Marks remote `host_id` as expanded/active without toggling it off. Returns `true` if newly inserted.
    pub fn mark_remote_expanded(&mut self, host_id: &str) -> bool {
        self.expanded_remote_hosts.insert(host_id.to_string())
    }

    pub fn remove_remote_host(&mut self, host_id: &str) {
        self.expanded_remote_hosts.remove(host_id);
    }

    pub fn expanded_remote_host_ids(&self) -> Vec<String> {
        self.expanded_remote_hosts.iter().cloned().collect()
    }
}

/// Filters an expanded remote host's loaded thread summaries against the sidebar search query.
pub fn filter_remote_threads<'a>(
    threads: &'a [RemoteThreadSummary],
    search_query: &str,
) -> Vec<&'a RemoteThreadSummary> {
    let needle = search_query.trim().to_lowercase();
    if needle.is_empty() {
        return threads.iter().collect();
    }
    threads
        .iter()
        .filter(|t| {
            t.title.to_lowercase().contains(&needle)
                || t.shared_workspace_id.to_lowercase().contains(&needle)
                || t.thread_id.to_lowercase().contains(&needle)
        })
        .collect()
}

/// Formats a 64-char hex DER X.509 SHA-256 fingerprint compactly for UI display.
pub fn format_short_fingerprint(sha256: &str) -> String {
    let trimmed = sha256.trim();
    if trimmed.len() <= 20 {
        return trimmed.to_string();
    }
    format!("{}…{}", &trimmed[..12], &trimmed[trimmed.len() - 8..])
}

/// Formats the remaining lifetime of a one-time pairing code.
/// Returns `(label, is_expired)`.
pub fn format_pairing_countdown(expires_at_ms: i64, now_ms: i64) -> (String, bool) {
    let remaining_ms = expires_at_ms.saturating_sub(now_ms);
    if remaining_ms <= 0 {
        return ("已过期".to_string(), true);
    }
    let total_secs = (remaining_ms + 999) / 1000;
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    if mins > 0 {
        (format!("剩余 {mins}m {secs:02}s"), false)
    } else {
        (format!("剩余 {secs}s"), false)
    }
}

/// Formats a compact host badge label for cross-host chips & drag previews.
pub fn format_short_host_tag(host_label: &str) -> String {
    let trimmed = host_label.trim();
    if trimmed.is_empty() {
        return "远程".to_string();
    }
    let mut chars = trimmed.chars();
    let short: String = chars.by_ref().take(12).collect();
    if chars.next().is_some() {
        format!("{short}…")
    } else {
        short
    }
}

/// Transient feedback banner displayed inside the multi-host pairing modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerModalFeedback {
    Success(String),
    Error(String),
}

#[allow(dead_code)]
pub struct PeerManagerModalProps<'a> {
    pub store: &'a WorkbenchStore,
    pub pairing_code_input: &'a Entity<InputState>,
    pub relay_url_input: &'a Entity<InputState>,
    pub issued_pairing_code: Option<&'a IssuedPairingCode>,
    pub now_ms: i64,
    pub feedback: Option<&'a PeerModalFeedback>,
    pub copied_key: Option<&'a str>,
}

/// Renders the compact L2 modal for multi-host pairing, peer revocation/removal,
/// and local shared workspace ID whitelist management (`M6-06`).
#[allow(dead_code)]
pub fn render_peer_manager_modal(
    theme: &GpuiTheme,
    props: PeerManagerModalProps<'_>,
    window: &Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let store = props.store;
    let input_focused = props
        .pairing_code_input
        .read(cx)
        .focus_handle(cx)
        .is_focused(window);
    let relay_input_focused = props
        .relay_url_input
        .read(cx)
        .focus_handle(cx)
        .is_focused(window);
    let has_code_input = !props.pairing_code_input.read(cx).value().trim().is_empty();
    let enabled_shared_count = store
        .shared_workspaces
        .iter()
        .filter(|w| w.enabled)
        .count();

    div()
        .id("peer-manager-modal-backdrop")
        .absolute()
        .inset_0()
        .bg(theme.bg.opacity(0.68))
        .flex()
        .items_center()
        .justify_center()
        .p(px(20.))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.close_peer_manager_modal(cx);
            }),
        )
        .child(
            div()
                .id("peer-manager-modal-card")
                .w(px(560.))
                .max_w_full()
                .max_h(px(660.))
                .rounded(theme.r_dock)
                .bg(theme.floating)
                .border_1()
                .border_color(theme.line_strong)
                .shadow(theme.sh_dock.clone())
                .flex()
                .flex_col()
                .overflow_hidden()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                // Header
                .child(
                    div()
                        .h(px(46.))
                        .px(px(16.))
                        .border_b_1()
                        .border_color(theme.line)
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .flex_shrink_0()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    svg()
                                        .path(IconName::Globe.path())
                                        .size(px(15.))
                                        .text_color(theme.text_muted),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_size))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .child("多主机联动 · 配对与共享工作区"),
                                ),
                        )
                        .child(
                            div()
                                .id("btn-close-peer-modal")
                                .w(px(28.))
                                .h(px(28.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.close_peer_manager_modal(cx);
                                }))
                                .child(
                                    svg()
                                        .path(IconName::X.path())
                                        .size(px(14.))
                                        .text_color(theme.text_muted),
                                ),
                        ),
                )
                // Scrollable body
                .child(
                    div()
                        .id("peer-manager-modal-body")
                        .flex_1()
                        .min_h(px(0.))
                        .p(px(16.))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap(px(12.))
                        // Feedback strip
                        .when_some(props.feedback, |col, fb| {
                            let (sig, text) = match fb {
                                PeerModalFeedback::Success(msg) => {
                                    (theme.signal(SignalPriority::Success), msg.as_str())
                                }
                                PeerModalFeedback::Error(msg) => {
                                    (theme.signal(SignalPriority::Error), msg.as_str())
                                }
                            };
                            col.child(
                                div()
                                    .px(px(10.))
                                    .py(px(7.))
                                    .rounded(theme.r_control)
                                    .bg(sig.bg)
                                    .border_1()
                                    .border_color(sig.border)
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .text_color(sig.ink)
                                    .child(text.to_string()),
                            )
                        })
                        // 1. Local host identity & one-time pairing code issuer
                        .child(render_local_identity_card(
                            theme,
                            store,
                            props.issued_pairing_code,
                            props.now_ms,
                            props.copied_key,
                            cx,
                        ))
                        // 1.5 Cloud Relay WSS outbound 443 configuration (`M7-03`)
                        .child(render_relay_config_card(
                            theme,
                            store,
                            props.relay_url_input,
                            relay_input_focused,
                            cx,
                        ))
                        // 2. Paste remote pairing code
                        .child(render_consume_pairing_card(
                            theme,
                            props.pairing_code_input,
                            input_focused,
                            has_code_input,
                            cx,
                        ))
                        // 3. Paired remote hosts (Revoke / Restore / Remove)
                        .child(render_paired_peers_card(theme, store, cx))
                        // 4. Local shared workspace ID whitelist
                        .child(render_shared_workspaces_card(
                            theme,
                            store,
                            enabled_shared_count,
                            props.copied_key,
                            cx,
                        )),
                ),
        )
}

#[allow(dead_code)]
fn render_local_identity_card(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    issued: Option<&IssuedPairingCode>,
    now_ms: i64,
    copied_key: Option<&str>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let identity = store.local_host_identity.as_ref();
    let host_id = identity
        .map(|id| id.host_id.clone())
        .unwrap_or_else(|| "尚未初始化".to_string());
    let full_fp = identity.map(|id| id.cert_sha256.clone()).unwrap_or_default();
    let short_fp = if full_fp.is_empty() {
        "-".to_string()
    } else {
        format_short_fingerprint(&full_fp)
    };
    let listen_label = store
        .peer_server_listen_addr
        .as_deref()
        .unwrap_or("按需监听（Tailnet）");
    let host_copied = copied_key == Some("peer-local-host-id");
    let fp_copied = copied_key == Some("peer-local-cert-fp");
    let code_copied = copied_key == Some("peer-issued-code");

    div()
        .rounded(theme.r_shell)
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line)
        .p(px(12.))
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child("本机身份与一次性配对码"),
                )
                .child(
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
                                .font(theme.fonts.mono_font.clone())
                                .font_features(theme.tabular_nums())
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .child(listen_label.to_string()),
                        ),
                ),
        )
        // Host ID row
        .child({
            let copy_host = host_id.clone();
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
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .flex_shrink_0()
                                .child("主机 ID"),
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
                        "btn-copy-local-host-id",
                        host_copied,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.copy_text_to_clipboard(
                                "peer-local-host-id".into(),
                                copy_host.clone(),
                                cx,
                            );
                        }),
                    ))
                })
        })
        // Cert fingerprint row
        .child({
            let copy_fp = full_fp.clone();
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
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .flex_shrink_0()
                                .child("SHA-256"),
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
                        "btn-copy-local-cert-fp",
                        fp_copied,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.copy_text_to_clipboard(
                                "peer-local-cert-fp".into(),
                                copy_fp.clone(),
                                cx,
                            );
                        }),
                    ))
                })
        })
        // Generate pairing code action + display box
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .id("btn-generate-pairing-code")
                        .h(px(28.))
                        .px(px(10.))
                        .rounded(theme.r_control)
                        .bg(theme.panel)
                        .border_1()
                        .border_color(theme.line_strong)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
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
                                .child("生成一次性配对码"),
                        ),
                )
                .when_some(issued, |row, code| {
                    let (countdown, expired) =
                        format_pairing_countdown(code.payload.expires_at_ms, now_ms);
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
        .when_some(issued, |col, issued_code| {
            let full_code = issued_code.code.clone();
            let preview: String = if full_code.len() > 54 {
                format!(
                    "{}…{}",
                    &full_code[..34],
                    &full_code[full_code.len() - 12..]
                )
            } else {
                full_code.clone()
            };
            col.child(
                div()
                    .px(px(9.))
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
                            .text_color(theme.text)
                            .truncate()
                            .child(preview),
                    )
                    .child(small_copy_button(
                        "btn-copy-pairing-code",
                        code_copied,
                        theme,
                        cx.listener(move |this, _, _, cx| {
                            this.copy_text_to_clipboard(
                                "peer-issued-code".into(),
                                full_code.clone(),
                                cx,
                            );
                        }),
                    )),
            )
        })
}

#[allow(dead_code)]
fn render_relay_config_card(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    relay_url_input: &Entity<InputState>,
    input_focused: bool,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let has_configured = store
        .peer_relay_url
        .as_deref()
        .is_some_and(|u| !u.trim().is_empty());
    let (badge_bg, badge_border, badge_fg, badge_label) = if store.peer_relay_connected {
        let sig = theme.signal(SignalPriority::Success);
        (sig.bg, sig.border, sig.ink, "Relay 已注册")
    } else if has_configured {
        let sig = theme.signal(SignalPriority::Pending);
        (
            sig.bg,
            sig.border,
            sig.ink,
            store
                .peer_relay_status_message
                .as_deref()
                .unwrap_or("Relay 连接中…"),
        )
    } else {
        (theme.inset, theme.line, theme.text_faint, "未配置 Relay")
    };

    div()
        .rounded(theme.r_shell)
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line)
        .p(px(12.))
        .flex()
        .flex_col()
        .gap(px(7.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child("云端 Relay 穿透（出站 443 WSS · 端到端 mTLS）"),
                )
                .child(
                    div()
                        .px(px(6.))
                        .h(px(24.))
                        .rounded(theme.r_chip)
                        .bg(badge_bg)
                        .border_1()
                        .border_color(badge_border)
                        .flex()
                        .items_center()
                        .flex_shrink_0()
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(badge_fg)
                                .truncate()
                                .max_w(px(160.))
                                .child(badge_label.to_string()),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .h(px(34.))
                        .px(px(8.))
                        .rounded(theme.r_control)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(if input_focused {
                            theme.line_strong
                        } else {
                            theme.line
                        })
                        .flex()
                        .items_center()
                        .text_size(px(theme.typo.ui_size))
                        .child(
                            Input::new(relay_url_input)
                                .appearance(false)
                                .bordered(false)
                                .text_size(px(theme.typo.ui_size)),
                        ),
                )
                .child(
                    div()
                        .id("btn-save-peer-relay-url")
                        .h(px(34.))
                        .px(px(11.))
                        .rounded(theme.r_control)
                        .bg(theme.panel)
                        .border_1()
                        .border_color(theme.line_strong)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.save_peer_relay_url(window, cx);
                        }))
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child("保存"),
                        ),
                ),
        )
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_faint)
                .child("Tailscale/直连不可达时自动回退至 Relay 隧道；生成配对码时自动附带此地址，留空保存可关闭。"),
        )
}

#[allow(dead_code)]
fn render_consume_pairing_card(
    theme: &GpuiTheme,
    pairing_code_input: &Entity<InputState>,
    input_focused: bool,
    has_code_input: bool,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    div()
        .rounded(theme.r_shell)
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line)
        .p(px(12.))
        .flex()
        .flex_col()
        .gap(px(7.))
        .child(
            div()
                .text_size(px(theme.typo.ui_sm_size))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .child("粘贴对端配对码"),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .h(px(34.))
                        .px(px(8.))
                        .rounded(theme.r_control)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(if input_focused {
                            theme.line_strong
                        } else {
                            theme.line
                        })
                        .flex()
                        .items_center()
                        .text_size(px(theme.typo.ui_size))
                        .child(
                            Input::new(pairing_code_input)
                                .appearance(false)
                                .bordered(false)
                                .text_size(px(theme.typo.ui_size)),
                        ),
                )
                .child(
                    div()
                        .id("btn-consume-pairing-code")
                        .h(px(34.))
                        .px(px(12.))
                        .rounded(theme.r_control)
                        .bg(if has_code_input {
                            theme.ink
                        } else {
                            theme.inset
                        })
                        .border_1()
                        .border_color(if has_code_input {
                            theme.ink
                        } else {
                            theme.line
                        })
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .when(has_code_input, |btn| {
                            btn.cursor_pointer()
                                .hover(|s| s.opacity(0.9))
                                .active(|s| s.bg(theme.active))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.submit_pairing_code(window, cx);
                                }))
                        })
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
}

#[allow(dead_code)]
fn render_paired_peers_card(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    div()
        .rounded(theme.r_shell)
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line)
        .p(px(12.))
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .font_features(theme.tabular_nums())
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child(format!("已配对远程主机（{}）", store.paired_peers.len())),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .child("mTLS 证书指纹固定"),
                ),
        )
        .when(store.paired_peers.is_empty(), |col| {
            col.child(
                div()
                    .px(px(10.))
                    .py(px(12.))
                    .rounded(theme.r_control)
                    .bg(theme.inset)
                    .border_1()
                    .border_color(theme.line)
                    .text_size(px(theme.typo.caption_size))
                    .text_color(theme.text_faint)
                    .child("尚未配对远程主机，粘贴对端 sbpair1: 配对码建立桌面双向 mTLS 信任（sbpair2: 请在「设置 → 多主机与中继」预览或由移动端扫码配对）。"),
            )
        })
        .children(store.paired_peers.iter().enumerate().map(|(idx, peer)| {
            let status = store.peer_connection_status(peer);
            let transport = store.peer_transport_kind(peer);
            let host_revoke = peer.host_id.clone();
            let host_remove = peer.host_id.clone();
            let next_revoked = !peer.revoked;
            let short_fp = format_short_fingerprint(&peer.cert_sha256);

            div()
                .id(SharedString::from(format!("paired-peer-row-{idx}")))
                .px(px(10.))
                .py(px(8.))
                .rounded(theme.r_control)
                .bg(theme.inset)
                .border_1()
                .border_color(if peer.revoked {
                    theme.signal_error.opacity(0.42)
                } else {
                    theme.line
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
                        .gap(px(6.))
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
                                .child(render_peer_status_pill(theme, status)),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.))
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "btn-peer-toggle-revoke-{idx}"
                                        )))
                                        .min_w(px(crate::theme::MIN_DANGEROUS_HIT_SIZE))
                                        .h(px(crate::theme::MIN_DANGEROUS_HIT_SIZE))
                                        .px(px(8.))
                                        .rounded(theme.r_chip)
                                        .bg(theme.panel)
                                        .border_1()
                                        .border_color(if peer.revoked {
                                            theme.signal_success.opacity(0.45)
                                        } else {
                                            theme.signal_pending.opacity(0.45)
                                        })
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .active(|s| s.bg(theme.active))
                                        .flex()
                                        .items_center()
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
                                                    theme.signal_success_ink
                                                } else {
                                                    theme.signal_pending_ink
                                                })
                                                .child(if peer.revoked {
                                                    "恢复"
                                                } else {
                                                    "吊销"
                                                }),
                                        ),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!("btn-peer-remove-{idx}")))
                                        .min_w(px(crate::theme::MIN_DANGEROUS_HIT_SIZE))
                                        .h(px(crate::theme::MIN_DANGEROUS_HIT_SIZE))
                                        .px(px(8.))
                                        .rounded(theme.r_chip)
                                        .bg(theme.signal_error.opacity(0.12))
                                        .border_1()
                                        .border_color(theme.signal_error.opacity(0.4))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.signal_error.opacity(0.2)))
                                        .active(|s| s.bg(theme.signal_error.opacity(0.3)))
                                        .flex()
                                        .items_center()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.remove_paired_peer(host_remove.clone(), cx);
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
        }))
}

#[allow(dead_code)]
fn render_shared_workspaces_card(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    enabled_count: usize,
    copied_key: Option<&str>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    div()
        .rounded(theme.r_shell)
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line)
        .p(px(12.))
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .font_features(theme.tabular_nums())
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child(format!("本机共享工作区白名单（已启用 {enabled_count}）")),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .child("仅暴露不透明 ID"),
                ),
        )
        .when(store.workspaces.is_empty(), |col| {
            col.child(
                div()
                    .px(px(10.))
                    .py(px(10.))
                    .rounded(theme.r_control)
                    .bg(theme.inset)
                    .border_1()
                    .border_color(theme.line)
                    .text_size(px(theme.typo.caption_size))
                    .text_color(theme.text_faint)
                    .child("暂无本地项目，请先在左栏「项目」中打开工作区目录。"),
            )
        })
        .children(store.workspaces.iter().enumerate().map(|(idx, ws)| {
            let shared_entry = store.shared_workspace_for_project(&ws.id);
            let is_enabled = shared_entry.is_some_and(|e| e.enabled);
            let existing_shared_id = shared_entry.map(|e| e.shared_workspace_id.clone());
            let project_id = ws.id.clone();
            let toggle_existing_id = existing_shared_id.clone();
            let copy_key = format!("shared-ws-id-{}", ws.id);
            let is_copied = copied_key == Some(copy_key.as_str());

            div()
                .id(SharedString::from(format!("shared-ws-row-{idx}")))
                .px(px(10.))
                .py(px(7.))
                .rounded(theme.r_control)
                .bg(theme.inset)
                .border_1()
                .border_color(if is_enabled {
                    theme.line_strong
                } else {
                    theme.line
                })
                .flex()
                .flex_col()
                .gap(px(5.))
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
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .truncate()
                                        .child(ws.name.clone()),
                                ),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("btn-toggle-shared-ws-{idx}")))
                                .h(px(26.))
                                .px(px(8.))
                                .rounded(theme.r_chip)
                                .cursor_pointer()
                                .bg(if is_enabled {
                                    theme.active
                                } else {
                                    theme.panel
                                })
                                .border_1()
                                .border_color(if is_enabled {
                                    theme.line_strong
                                } else {
                                    theme.line
                                })
                                .hover(|s| s.bg(theme.hover))
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_shared_workspace_enabled(
                                        project_id.clone(),
                                        toggle_existing_id.clone(),
                                        !is_enabled,
                                        cx,
                                    );
                                }))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(if is_enabled {
                                            theme.text
                                        } else {
                                            theme.text_muted
                                        })
                                        .child(if is_enabled { "已共享" } else { "未共享" }),
                                ),
                        ),
                )
                .when_some(existing_shared_id.filter(|_| is_enabled), |col, sw_id| {
                    let sw_copy = sw_id.clone();
                    col.child(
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
                                    .font(theme.fonts.mono_font.clone())
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_muted)
                                    .truncate()
                                    .child(format!("ID: {sw_id}")),
                            )
                            .child(small_copy_button(
                                SharedString::from(format!("btn-copy-shared-ws-{idx}")),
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
                })
        }))
}

/// Maps peer host connection status to the unified 5-level `SignalPriority`.
/// Normal online and idle hosts strictly stay neutral gray (`SignalPriority::Idle`).
fn peer_status_priority(status: PeerConnectionStatus) -> SignalPriority {
    match status {
        PeerConnectionStatus::Offline | PeerConnectionStatus::Revoked => SignalPriority::Error,
        PeerConnectionStatus::Reconnecting => SignalPriority::Pending,
        PeerConnectionStatus::Online | PeerConnectionStatus::Idle => SignalPriority::Idle,
    }
}

pub fn render_peer_status_dot(theme: &GpuiTheme, status: PeerConnectionStatus) -> impl IntoElement {
    let sig = theme.signal(peer_status_priority(status));
    div()
        .w(px(6.5))
        .h(px(6.5))
        .rounded_full()
        .bg(sig.dot)
        .flex_shrink_0()
}

pub fn render_peer_status_pill(
    theme: &GpuiTheme,
    status: PeerConnectionStatus,
) -> impl IntoElement {
    let sig = theme.signal(peer_status_priority(status));
    div()
        .px(px(6.))
        .h(px(24.))
        .rounded(theme.r_chip)
        .bg(sig.bg)
        .border_1()
        .border_color(sig.border)
        .flex()
        .items_center()
        .flex_shrink_0()
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(sig.ink)
                .child(status.label()),
        )
}

pub fn render_transport_badge(theme: &GpuiTheme, transport: PeerTransportKind) -> impl IntoElement {
    div()
        .px(px(5.))
        .h(px(24.))
        .rounded(theme.r_chip)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .flex()
        .items_center()
        .flex_shrink_0()
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.text_muted)
                .child(transport.label()),
        )
}

pub fn small_copy_button(
    id: impl Into<SharedString>,
    copied: bool,
    theme: &GpuiTheme,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    let copied_sig = theme.signal(SignalPriority::Success);
    div()
        .id(id.into())
        .h(px(26.))
        .px(px(7.))
        .rounded(theme.r_chip)
        .bg(theme.panel)
        .border_1()
        .border_color(if copied {
            copied_sig.border
        } else {
            theme.line
        })
        .cursor_pointer()
        .hover(|s| s.bg(theme.hover))
        .active(|s| s.bg(theme.active))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(3.))
        .flex_shrink_0()
        .on_click(on_click)
        .child(
            svg()
                .path(if copied {
                    IconName::Check.path()
                } else {
                    IconName::Copy.path()
                })
                .size(px(10.))
                .text_color(if copied {
                    copied_sig.ink
                } else {
                    theme.text_faint
                }),
        )
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(if copied {
                    copied_sig.ink
                } else {
                    theme.text_muted
                })
                .child(if copied { "已复制" } else { "复制" }),
        )
}
