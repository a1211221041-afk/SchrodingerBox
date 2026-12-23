use std::collections::{BTreeMap, BTreeSet};

use gpui::{
    Bounds, Context, InteractiveElement, IntoElement, ParentElement, Pixels, SharedString,
    StatefulInteractiveElement, Styled, Window, canvas, div, fill, point,
    prelude::FluentBuilder as _, px, rgb, size, svg,
};
use gpui_component::input::Input;
use gpui_kit_assets::IconName;
use workbench_core::model::{HarnessKind, ModelOption, PeerConnectionStatus};
use workbench_core::peer::grant::{
    LEGACY_PAIRING_V2_PREFIX, PAIRING_V2_PREFIX, PeerCapabilities, PeerCapabilityKind,
    PeerGrantDraft, PeerPermissionGrant, decode_pairing_v2_code, validate_grant_draft,
};
use workbench_core::peer::{
    IssuedPairingCode, LEGACY_PAIRING_CODE_PREFIX, PAIRING_CODE_PREFIX, decode_pairing_code,
};
use workbench_core::store::unix_epoch_ms;
use workbench_core::theme::SignalPriority;

use crate::settings::qr::{QR_QUIET_ZONE_MODULES, QrCode};
use crate::settings::state::GeneratedPermissionedInvite;
use crate::settings::{SettingsSection, SettingsSnapshot, SettingsWindow};
use crate::sidebar::peer_panel::{
    format_pairing_countdown, format_short_fingerprint, render_peer_status_dot,
    render_transport_badge, small_copy_button,
};
use crate::theme::GpuiTheme;

use super::{
    render_choice_pill, render_hairline_panel, render_kv_row, render_section_card,
    render_segmented_tray,
};

/// Canonical engine display order inside the permissioned pairing & grant editors (`WO-119A-2`).
pub const GRANT_HARNESS_ORDER: [HarnessKind; 3] =
    [HarnessKind::Codex, HarnessKind::Agy, HarnessKind::Pi];

/// Quick capability presets presented in Step 3 of the permissioned grant workflow (`WO-119A-2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerGrantPreset {
    ReadOnly,
    Collaborate,
    AdvancedApproval,
}

impl PeerGrantPreset {
    pub const ALL: [Self; 3] = [Self::ReadOnly, Self::Collaborate, Self::AdvancedApproval];

    pub const fn label(self) -> &'static str {
        match self {
            Self::ReadOnly => "只读浏览",
            Self::Collaborate => "协作对话",
            Self::AdvancedApproval => "高级审批",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::ReadOnly => "默认：浏览会话、文件、Diff、附件与用量",
            Self::Collaborate => "额外开启新建会话、发送消息、引导与停止",
            Self::AdvancedApproval => "额外开启处理审批、回答提问、文件与 Diff 读取",
        }
    }

    pub const fn capabilities(self) -> PeerCapabilities {
        match self {
            Self::ReadOnly => PeerCapabilities::read_only(),
            Self::Collaborate => {
                let mut caps = PeerCapabilities::read_only();
                caps.allow_create_thread = true;
                caps.allow_send = true;
                caps.allow_steer = true;
                caps.allow_stop = true;
                caps
            }
            Self::AdvancedApproval => {
                let mut caps = Self::Collaborate.capabilities();
                caps.allow_resolve_approval = true;
                caps.allow_answer_question = true;
                caps.allow_read_files = true;
                caps.allow_read_diff = true;
                caps
            }
        }
    }

    pub fn detect(caps: &PeerCapabilities) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|preset| &preset.capabilities() == caps)
    }
}

/// Human-readable capability tier label for summaries and badges.
pub fn capability_preset_label(caps: &PeerCapabilities) -> &'static str {
    match PeerGrantPreset::detect(caps) {
        Some(preset) => preset.label(),
        None => "自定义权限",
    }
}

/// Coarse read-only vs read-write tag displayed on paired peer grant badges.
pub fn peer_grant_read_write_tag(caps: &PeerCapabilities) -> &'static str {
    if caps.allow_create_thread
        || caps.allow_send
        || caps.allow_steer
        || caps.allow_stop
        || caps.allow_change_config
        || caps.allow_resolve_approval
        || caps.allow_answer_question
        || caps.allow_upload
        || caps.allow_delegate
        || caps.allow_watch
    {
        "读写"
    } else {
        "只读"
    }
}

/// Toggles one fine-grained boolean capability bit on [`PeerCapabilities`].
pub fn toggle_capability_bit(caps: &mut PeerCapabilities, cap: PeerCapabilityKind) {
    match cap {
        PeerCapabilityKind::ListThreads => caps.allow_list_threads = !caps.allow_list_threads,
        PeerCapabilityKind::ReadThread => caps.allow_read_thread = !caps.allow_read_thread,
        PeerCapabilityKind::CreateThread => caps.allow_create_thread = !caps.allow_create_thread,
        PeerCapabilityKind::Send => caps.allow_send = !caps.allow_send,
        PeerCapabilityKind::Steer => caps.allow_steer = !caps.allow_steer,
        PeerCapabilityKind::Stop => caps.allow_stop = !caps.allow_stop,
        PeerCapabilityKind::ChangeConfig => caps.allow_change_config = !caps.allow_change_config,
        PeerCapabilityKind::ResolveApproval => {
            caps.allow_resolve_approval = !caps.allow_resolve_approval
        }
        PeerCapabilityKind::AnswerQuestion => {
            caps.allow_answer_question = !caps.allow_answer_question
        }
        PeerCapabilityKind::ReadFiles => caps.allow_read_files = !caps.allow_read_files,
        PeerCapabilityKind::ReadDiff => caps.allow_read_diff = !caps.allow_read_diff,
        PeerCapabilityKind::Upload => caps.allow_upload = !caps.allow_upload,
        PeerCapabilityKind::ReadAttachment => {
            caps.allow_read_attachment = !caps.allow_read_attachment
        }
        PeerCapabilityKind::ReadToolOutput => {
            caps.allow_read_tool_output = !caps.allow_read_tool_output
        }
        PeerCapabilityKind::ViewUsage => caps.allow_view_usage = !caps.allow_view_usage,
        PeerCapabilityKind::Delegate => caps.allow_delegate = !caps.allow_delegate,
        PeerCapabilityKind::Watch => caps.allow_watch = !caps.allow_watch,
    }
}

const CAPABILITY_GROUPS: [(&str, &[(PeerCapabilityKind, &str)]); 3] = [
    (
        "浏览与读取",
        &[
            (PeerCapabilityKind::ListThreads, "会话列表"),
            (PeerCapabilityKind::ReadThread, "读取会话"),
            (PeerCapabilityKind::ReadFiles, "读取文件"),
            (PeerCapabilityKind::ReadDiff, "查看 Diff"),
            (PeerCapabilityKind::ReadAttachment, "读取附件"),
            (PeerCapabilityKind::ReadToolOutput, "工具输出"),
            (PeerCapabilityKind::ViewUsage, "查看用量"),
        ],
    ),
    (
        "对话与执行",
        &[
            (PeerCapabilityKind::CreateThread, "新建会话"),
            (PeerCapabilityKind::Send, "发送消息"),
            (PeerCapabilityKind::Steer, "引导执行"),
            (PeerCapabilityKind::Stop, "停止运行"),
            (PeerCapabilityKind::ChangeConfig, "修改配置"),
            (PeerCapabilityKind::Upload, "上传附件"),
        ],
    ),
    (
        "审批与协同",
        &[
            (PeerCapabilityKind::ResolveApproval, "处理审批"),
            (PeerCapabilityKind::AnswerQuestion, "回答提问"),
            (PeerCapabilityKind::Delegate, "委派子任务"),
            (PeerCapabilityKind::Watch, "监听状态"),
        ],
    ),
];

/// Fallback default model ID offered when a harness has no cached dynamic catalog yet.
fn fallback_default_model_id(harness: HarnessKind) -> String {
    ModelOption::default_catalog()
        .into_iter()
        .find(|m| m.harness == harness)
        .map(|m| m.id)
        .unwrap_or_else(|| match harness {
            HarnessKind::Codex => "gpt-5.4".to_string(),
            HarnessKind::Agy => "gemini-2.5-pro".to_string(),
            HarnessKind::Pi => "claude-sonnet-4".to_string(),
        })
}

/// Interactive draft state shared between the permissioned pairing generator and the inline
/// paired-peer grant editor (`WO-119A-2`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerGrantDraftState {
    pub selected_workspace_ids: BTreeSet<String>,
    pub selected_harnesses: BTreeSet<HarnessKind>,
    pub selected_models: BTreeMap<HarnessKind, BTreeSet<String>>,
    pub capabilities: PeerCapabilities,
    pub custom_caps_expanded: bool,
    pub expires_at_ms: Option<i64>,
}

impl Default for PeerGrantDraftState {
    fn default() -> Self {
        Self {
            selected_workspace_ids: BTreeSet::new(),
            selected_harnesses: BTreeSet::new(),
            selected_models: BTreeMap::new(),
            capabilities: PeerCapabilities::read_only(),
            custom_caps_expanded: false,
            expires_at_ms: None,
        }
    }
}

impl PeerGrantDraftState {
    pub fn from_grant(grant: &PeerPermissionGrant) -> Self {
        let mut selected_models = BTreeMap::new();
        for (harness, list) in &grant.allowed_models {
            let set: BTreeSet<String> = list
                .iter()
                .map(|m| m.trim().to_string())
                .filter(|m| !m.is_empty())
                .collect();
            if !set.is_empty() {
                selected_models.insert(*harness, set);
            }
        }
        let custom_caps_expanded = PeerGrantPreset::detect(&grant.capabilities).is_none();
        Self {
            selected_workspace_ids: grant.allowed_workspace_ids.iter().cloned().collect(),
            selected_harnesses: grant.allowed_harnesses.iter().copied().collect(),
            selected_models,
            capabilities: grant.capabilities.clone(),
            custom_caps_expanded,
            expires_at_ms: grant.expires_at_ms,
        }
    }

    pub fn toggle_workspace(&mut self, shared_workspace_id: &str) {
        let trimmed = shared_workspace_id.trim();
        if trimmed.is_empty() {
            return;
        }
        if !self.selected_workspace_ids.remove(trimmed) {
            self.selected_workspace_ids.insert(trimmed.to_string());
        }
    }

    pub fn toggle_harness(&mut self, harness: HarnessKind, catalog_models: &[ModelOption]) {
        if self.selected_harnesses.remove(&harness) {
            return;
        }
        self.selected_harnesses.insert(harness);
        let entry = self.selected_models.entry(harness).or_default();
        if entry.is_empty()
            && let Some(first) = catalog_models.first()
        {
            entry.insert(first.id.clone());
        }
    }

    pub fn toggle_model(&mut self, harness: HarnessKind, model_id: &str) {
        let trimmed = model_id.trim();
        if trimmed.is_empty() {
            return;
        }
        let entry = self.selected_models.entry(harness).or_default();
        if !entry.remove(trimmed) {
            entry.insert(trimmed.to_string());
            self.selected_harnesses.insert(harness);
        }
    }

    pub fn add_manual_model(
        &mut self,
        harness: HarnessKind,
        raw_model_id: &str,
    ) -> Result<(), String> {
        let trimmed = raw_model_id.trim();
        if trimmed.is_empty() {
            return Err("请输入有效的模型 ID".to_string());
        }
        if trimmed.len() > 256 || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err("模型 ID 含非法控制字符或超过 256 字符限制".to_string());
        }
        self.selected_harnesses.insert(harness);
        self.selected_models
            .entry(harness)
            .or_default()
            .insert(trimmed.to_string());
        Ok(())
    }

    pub fn apply_preset(&mut self, preset: PeerGrantPreset) {
        self.capabilities = preset.capabilities();
    }

    pub fn toggle_capability(&mut self, cap: PeerCapabilityKind) {
        toggle_capability_bit(&mut self.capabilities, cap);
    }

    pub fn selected_model_count(&self) -> usize {
        self.selected_harnesses
            .iter()
            .map(|h| self.selected_models.get(h).map_or(0, BTreeSet::len))
            .sum()
    }

    pub fn to_core_draft(&self) -> PeerGrantDraft {
        let mut allowed_models = BTreeMap::new();
        for &harness in &self.selected_harnesses {
            let models: Vec<String> = self
                .selected_models
                .get(&harness)
                .map(|set| set.iter().cloned().collect())
                .unwrap_or_default();
            if !models.is_empty() {
                allowed_models.insert(harness, models);
            }
        }
        PeerGrantDraft {
            allowed_workspace_ids: self.selected_workspace_ids.iter().cloned().collect(),
            allowed_harnesses: self.selected_harnesses.iter().copied().collect(),
            allowed_models,
            capabilities: self.capabilities.clone(),
            expires_at_ms: self.expires_at_ms,
        }
    }

    /// Validates this draft locally and through Core's `validate_grant_draft`, returning
    /// user-facing missing-item messages on failure.
    pub fn validate(&self) -> Result<PeerGrantDraft, Vec<String>> {
        let mut missing = Vec::new();
        if self.selected_workspace_ids.is_empty() {
            missing.push("请至少勾选 1 个已共享的工作区".to_string());
        }
        if self.selected_harnesses.is_empty() {
            missing.push("请至少勾选 1 个允许的引擎".to_string());
        } else {
            for &harness in &self.selected_harnesses {
                let count = self.selected_models.get(&harness).map_or(0, BTreeSet::len);
                if count == 0 {
                    missing.push(format!(
                        "请为 {} 至少选择或录入 1 个白名单模型",
                        harness.label()
                    ));
                }
            }
        }
        if !missing.is_empty() {
            return Err(missing);
        }
        validate_grant_draft(&self.to_core_draft()).map_err(|err| vec![err.to_string()])
    }

    pub fn summary_line(&self) -> String {
        format!(
            "已选 {} 个工作区 · {} 个引擎 · {} 个模型 · {}",
            self.selected_workspace_ids.len(),
            self.selected_harnesses.len(),
            self.selected_model_count(),
            capability_preset_label(&self.capabilities)
        )
    }
}

/// Real-time local preview produced from user-pasted `sbpair2:` / `sbpair1:` (and legacy
/// `wbpair2:` / `wbpair1:`) pairing codes.
///
/// Security invariant: deliberately omits `secret` and `nonce` fields so secrets can never be
/// formatted or rendered anywhere in UI previews or logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairingCodePreview {
    Empty,
    ValidV2 {
        invite_id: String,
        host_id: String,
        display_name: String,
        fingerprint_prefix_12: String,
        workspace_count: usize,
        harness_count: usize,
        model_count: usize,
        capability_summary: String,
        grant_digest_prefix_12: String,
        expires_at_ms: i64,
        expired: bool,
        has_relay: bool,
        endpoint_count: usize,
    },
    ValidV1 {
        host_id: String,
        display_name: String,
        fingerprint_prefix_12: String,
        expires_at_ms: i64,
        expired: bool,
        has_relay: bool,
        endpoint_count: usize,
    },
    Invalid {
        message: String,
    },
}

fn prefix_12(hex: &str) -> String {
    hex.chars().take(12).collect()
}

fn format_capability_tags(tags: &[String]) -> String {
    if tags.is_empty() {
        return "无能力标签".to_string();
    }
    tags.iter()
        .map(|tag| match tag.as_str() {
            "browse" => "浏览",
            "execute" => "执行",
            "approve" => "审批",
            other => other,
        })
        .collect::<Vec<_>>()
        .join(" / ")
}

/// Locally parses a pasted `sbpair2:` / `sbpair1:` (or legacy `wbpair2:` / `wbpair1:`) pairing
/// code for live UI verification without leaking any embedded secret or nonce (`WO-119A-2`/`WO-130`).
pub fn parse_pairing_code_preview(raw: &str, now_ms: i64) -> PairingCodePreview {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return PairingCodePreview::Empty;
    }
    if trimmed.starts_with(PAIRING_V2_PREFIX) || trimmed.starts_with(LEGACY_PAIRING_V2_PREFIX) {
        match decode_pairing_v2_code(trimmed) {
            Ok(payload) => PairingCodePreview::ValidV2 {
                invite_id: payload.invite_id,
                host_id: payload.issuer_host_id,
                display_name: payload.issuer_display_name,
                fingerprint_prefix_12: prefix_12(&payload.issuer_fp),
                workspace_count: payload.summary.workspace_count,
                harness_count: payload.summary.harness_count,
                model_count: payload.summary.model_count,
                capability_summary: format_capability_tags(&payload.summary.capability_tags),
                grant_digest_prefix_12: prefix_12(&payload.grant_digest),
                expires_at_ms: payload.expires_at_ms,
                expired: now_ms >= payload.expires_at_ms,
                has_relay: payload.relay_url.is_some(),
                endpoint_count: payload.endpoints.len(),
            },
            Err(err) => PairingCodePreview::Invalid {
                message: format!("sbpair2 配对码校验失败：{err}"),
            },
        }
    } else if trimmed.starts_with(PAIRING_CODE_PREFIX)
        || trimmed.starts_with(LEGACY_PAIRING_CODE_PREFIX)
    {
        match decode_pairing_code(trimmed) {
            Ok(payload) => PairingCodePreview::ValidV1 {
                host_id: payload.host_id,
                display_name: payload.display_name,
                fingerprint_prefix_12: prefix_12(&payload.cert_sha256),
                expires_at_ms: payload.expires_at_ms,
                expired: now_ms >= payload.expires_at_ms,
                has_relay: payload.relay_url.is_some(),
                endpoint_count: payload.endpoints.len(),
            },
            Err(err) => PairingCodePreview::Invalid {
                message: format!("sbpair1 配对码校验失败：{err}"),
            },
        }
    } else {
        PairingCodePreview::Invalid {
            message: "配对码格式无效：必须以 sbpair2: 或 sbpair1: 开头（兼容旧版 wbpair2:/wbpair1:）"
                .to_string(),
        }
    }
}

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
    let raw_pairing_input = pairing_input.read(cx).value().to_string();
    let tailnet_ips = window_view.tailnet_ips();
    let tailnet_probing = window_view.is_tailnet_probing();
    let tailnet_probed_once = window_view.tailnet_probed_once();

    div()
        .flex()
        .flex_col()
        .gap(px(16.))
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
        .child(render_permissioned_pairing_card(
            theme,
            snap,
            window_view,
            generate_expanded,
            issued_code,
            copied_key,
            cx,
        ))
        .child(render_consume_pairing_card(
            theme,
            consume_expanded,
            pairing_input,
            &raw_pairing_input,
            cx,
        ))
        .child(render_paired_peers_card(theme, snap, window_view, cx))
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
        .child(render_shared_summary_card(theme, snap, cx))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GrantEditorMode {
    PairingGenerator,
    InlinePeerEdit,
}

#[allow(clippy::too_many_arguments)]
fn render_grant_scope_editor(
    mode: GrantEditorMode,
    id_prefix: &'static str,
    theme: &GpuiTheme,
    snap: &SettingsSnapshot,
    draft: &PeerGrantDraftState,
    window_view: &SettingsWindow,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let enabled_shared: Vec<_> = snap
        .shared_workspaces
        .iter()
        .filter(|w| w.enabled)
        .collect();
    let enabled_id_set: BTreeSet<&str> = enabled_shared
        .iter()
        .map(|w| w.shared_workspace_id.as_str())
        .collect();
    let stale_selected_ws: Vec<String> = draft
        .selected_workspace_ids
        .iter()
        .filter(|id| !enabled_id_set.contains(id.as_str()))
        .cloned()
        .collect();

    // Step 1: Workspaces
    let mut step1_body = div().flex().flex_col().gap(px(8.)).child(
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
                    .child("Step 1 · 选择可访问工作目录"),
            )
            .child(
                div()
                    .font(theme.fonts.mono_font.clone())
                    .font_features(theme.tabular_nums())
                    .text_size(px(theme.typo.caption_size))
                    .text_color(theme.text_faint)
                    .child(format!(
                        "已选 {} / {} 个已共享工作区",
                        draft.selected_workspace_ids.len(),
                        enabled_shared.len()
                    )),
            ),
    );

    if enabled_shared.is_empty() && stale_selected_ws.is_empty() {
        step1_body = step1_body.child(
            div()
                .p(px(10.))
                .rounded(theme.r_control)
                .bg(theme.panel)
                .border_1()
                .border_color(theme.line)
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .child("当前尚无已启用共享的工作区，请先前往「工作区」页开启项目共享白名单。"),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("{id_prefix}-goto-workspaces")))
                        .h(px(28.))
                        .px(px(10.))
                        .rounded(theme.r_control)
                        .bg(theme.ink)
                        .cursor_pointer()
                        .hover(|s| s.opacity(0.9))
                        .active(|s| s.bg(theme.press_ink_bg()))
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
                                .text_color(theme.ink_fg)
                                .child("前往工作区开启共享 →"),
                        ),
                ),
        );
    } else {
        let mut ws_wrap = div().flex().flex_row().flex_wrap().gap(px(6.));
        for (idx, rec) in enabled_shared.iter().enumerate() {
            let ws_id = rec.shared_workspace_id.clone();
            let selected = draft.selected_workspace_ids.contains(&ws_id);
            let ws_name = snap
                .workspaces
                .iter()
                .find(|w| w.id == rec.project_id)
                .map(|w| w.name.clone())
                .unwrap_or_else(|| rec.project_id.clone());
            let click_ws_id = ws_id.clone();
            ws_wrap = ws_wrap.child(
                div()
                    .id(SharedString::from(format!("{id_prefix}-ws-{idx}")))
                    .h(px(30.))
                    .px(px(10.))
                    .rounded(theme.r_chip)
                    .cursor_pointer()
                    .bg(if selected { theme.active } else { theme.panel })
                    .border_1()
                    .border_color(if selected {
                        theme.brand
                    } else {
                        theme.line
                    })
                    .hover(|s| s.bg(theme.hover))
                    .active(|s| s.bg(theme.active))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .on_click(cx.listener(move |this, _, _, cx| match mode {
                        GrantEditorMode::PairingGenerator => {
                            this.toggle_pairing_grant_workspace(click_ws_id.clone(), cx);
                        }
                        GrantEditorMode::InlinePeerEdit => {
                            this.toggle_editing_grant_workspace(click_ws_id.clone(), cx);
                        }
                    }))
                    .child(
                        svg()
                            .path(if selected {
                                IconName::SquareCheck.path()
                            } else {
                                IconName::Square.path()
                            })
                            .size(px(13.))
                            .text_color(if selected {
                                theme.brand
                            } else {
                                theme.text_faint
                            }),
                    )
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
                            .child(ws_name),
                    )
                    .child(
                        div()
                            .font(theme.fonts.mono_font.clone())
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_faint)
                            .child(ws_id),
                    ),
            );
        }
        for (sidx, stale_id) in stale_selected_ws.iter().enumerate() {
            let click_ws_id = stale_id.clone();
            let err_sig = theme.signal(SignalPriority::Pending);
            ws_wrap = ws_wrap.child(
                div()
                    .id(SharedString::from(format!("{id_prefix}-ws-stale-{sidx}")))
                    .h(px(30.))
                    .px(px(10.))
                    .rounded(theme.r_chip)
                    .cursor_pointer()
                    .bg(err_sig.bg)
                    .border_1()
                    .border_color(err_sig.border)
                    .hover(|s| s.opacity(0.88))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .on_click(cx.listener(move |this, _, _, cx| match mode {
                        GrantEditorMode::PairingGenerator => {
                            this.toggle_pairing_grant_workspace(click_ws_id.clone(), cx);
                        }
                        GrantEditorMode::InlinePeerEdit => {
                            this.toggle_editing_grant_workspace(click_ws_id.clone(), cx);
                        }
                    }))
                    .child(
                        svg()
                            .path(IconName::SquareCheck.path())
                            .size(px(13.))
                            .text_color(err_sig.ink),
                    )
                    .child(
                        div()
                            .font(theme.fonts.mono_font.clone())
                            .text_size(px(theme.typo.caption_size))
                            .text_color(err_sig.ink)
                            .child(format!("{stale_id}（共享已停用，点击移除）")),
                    ),
            );
        }
        step1_body = step1_body.child(ws_wrap);
    }

    // Step 2: Harnesses & Models
    let mut step2_body = div().flex().flex_col().gap(px(8.)).child(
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
                    .child("Step 2 · 选择允许的引擎与模型白名单"),
            )
            .child(
                div()
                    .font(theme.fonts.mono_font.clone())
                    .font_features(theme.tabular_nums())
                    .text_size(px(theme.typo.caption_size))
                    .text_color(theme.text_faint)
                    .child(format!(
                        "{} 个引擎 · {} 个模型",
                        draft.selected_harnesses.len(),
                        draft.selected_model_count()
                    )),
            ),
    );

    for harness in GRANT_HARNESS_ORDER {
        let harness_selected = draft.selected_harnesses.contains(&harness);
        let catalog = snap
            .models_by_harness
            .get(&harness)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let selected_set = draft.selected_models.get(&harness);
        let selected_count = selected_set.map_or(0, BTreeSet::len);
        let catalog_ids: BTreeSet<&str> = catalog.iter().map(|m| m.id.as_str()).collect();
        let manual_only_models: Vec<String> = selected_set
            .map(|set| {
                set.iter()
                    .filter(|id| !catalog_ids.contains(id.as_str()))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let manual_input = match mode {
            GrantEditorMode::PairingGenerator => window_view.grant_manual_model_input(harness),
            GrantEditorMode::InlinePeerEdit => window_view.edit_grant_manual_model_input(harness),
        };

        let mut harness_box = div()
            .p(px(9.))
            .rounded(theme.r_control)
            .bg(theme.panel)
            .border_1()
            .border_color(if harness_selected {
                theme.line_strong
            } else {
                theme.line
            })
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .id(SharedString::from(format!(
                        "{id_prefix}-harness-{}",
                        harness.code()
                    )))
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .on_click(cx.listener(move |this, _, _, cx| match mode {
                        GrantEditorMode::PairingGenerator => {
                            this.toggle_pairing_grant_harness(harness, cx);
                        }
                        GrantEditorMode::InlinePeerEdit => {
                            this.toggle_editing_grant_harness(harness, cx);
                        }
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(7.))
                            .child(
                                svg()
                                    .path(if harness_selected {
                                        IconName::SquareCheck.path()
                                    } else {
                                        IconName::Square.path()
                                    })
                                    .size(px(14.))
                                    .text_color(if harness_selected {
                                        theme.brand
                                    } else {
                                        theme.text_faint
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(if harness_selected {
                                        theme.text
                                    } else {
                                        theme.text_muted
                                    })
                                    .child(harness.label()),
                            )
                            .child(
                                div()
                                    .font(theme.fonts.mono_font.clone())
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_faint)
                                    .child(format!("目录 {} 个模型", catalog.len())),
                            ),
                    )
                    .child(
                        div()
                            .font(theme.fonts.mono_font.clone())
                            .font_features(theme.tabular_nums())
                            .text_size(px(theme.typo.caption_size))
                            .text_color(if harness_selected && selected_count == 0 {
                                theme.signal_error_ink
                            } else {
                                theme.text_muted
                            })
                            .child(if harness_selected {
                                format!("已选 {selected_count} 个模型")
                            } else {
                                "未启用".to_string()
                            }),
                    ),
            );

        if harness_selected {
            let mut models_wrap = div().flex().flex_row().flex_wrap().gap(px(6.));
            if catalog.is_empty() {
                let fallback_id = fallback_default_model_id(harness);
                let is_checked = selected_set.is_some_and(|s| s.contains(&fallback_id));
                let click_id = fallback_id.clone();
                models_wrap = models_wrap.child(
                    div()
                        .id(SharedString::from(format!(
                            "{id_prefix}-fallback-model-{}",
                            harness.code()
                        )))
                        .h(px(26.))
                        .px(px(8.))
                        .rounded(theme.r_chip)
                        .cursor_pointer()
                        .bg(if is_checked { theme.active } else { theme.inset })
                        .border_1()
                        .border_color(if is_checked { theme.brand } else { theme.line })
                        .hover(|s| s.bg(theme.hover))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .on_click(cx.listener(move |this, _, _, cx| match mode {
                            GrantEditorMode::PairingGenerator => {
                                this.toggle_pairing_grant_model(harness, click_id.clone(), cx);
                            }
                            GrantEditorMode::InlinePeerEdit => {
                                this.toggle_editing_grant_model(harness, click_id.clone(), cx);
                            }
                        }))
                        .child(
                            svg()
                                .path(if is_checked {
                                    IconName::SquareCheck.path()
                                } else {
                                    IconName::Square.path()
                                })
                                .size(px(12.))
                                .text_color(if is_checked {
                                    theme.brand
                                } else {
                                    theme.text_faint
                                }),
                        )
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text)
                                .child(format!("默认：{fallback_id}")),
                        ),
                );
            } else {
                for (m_idx, model) in catalog.iter().enumerate() {
                    let is_checked = selected_set.is_some_and(|s| s.contains(&model.id));
                    let click_id = model.id.clone();
                    models_wrap = models_wrap.child(
                        div()
                            .id(SharedString::from(format!(
                                "{id_prefix}-model-{}-{m_idx}",
                                harness.code()
                            )))
                            .h(px(26.))
                            .px(px(8.))
                            .rounded(theme.r_chip)
                            .cursor_pointer()
                            .bg(if is_checked { theme.active } else { theme.inset })
                            .border_1()
                            .border_color(if is_checked { theme.brand } else { theme.line })
                            .hover(|s| s.bg(theme.hover))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.))
                            .on_click(cx.listener(move |this, _, _, cx| match mode {
                                GrantEditorMode::PairingGenerator => {
                                    this.toggle_pairing_grant_model(harness, click_id.clone(), cx);
                                }
                                GrantEditorMode::InlinePeerEdit => {
                                    this.toggle_editing_grant_model(harness, click_id.clone(), cx);
                                }
                            }))
                            .child(
                                svg()
                                    .path(if is_checked {
                                        IconName::SquareCheck.path()
                                    } else {
                                        IconName::Square.path()
                                    })
                                    .size(px(12.))
                                    .text_color(if is_checked {
                                        theme.brand
                                    } else {
                                        theme.text_faint
                                    }),
                            )
                            .child(
                                div()
                                    .font(theme.fonts.mono_font.clone())
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(if is_checked {
                                        theme.text
                                    } else {
                                        theme.text_muted
                                    })
                                    .child(model.id.clone()),
                            ),
                    );
                }
            }

            for (c_idx, custom_id) in manual_only_models.iter().enumerate() {
                let click_id = custom_id.clone();
                models_wrap = models_wrap.child(
                    div()
                        .id(SharedString::from(format!(
                            "{id_prefix}-custom-model-{}-{c_idx}",
                            harness.code()
                        )))
                        .h(px(26.))
                        .px(px(8.))
                        .rounded(theme.r_chip)
                        .cursor_pointer()
                        .bg(theme.active)
                        .border_1()
                        .border_color(theme.brand)
                        .hover(|s| s.bg(theme.hover))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .on_click(cx.listener(move |this, _, _, cx| match mode {
                            GrantEditorMode::PairingGenerator => {
                                this.toggle_pairing_grant_model(harness, click_id.clone(), cx);
                            }
                            GrantEditorMode::InlinePeerEdit => {
                                this.toggle_editing_grant_model(harness, click_id.clone(), cx);
                            }
                        }))
                        .child(
                            svg()
                                .path(IconName::SquareCheck.path())
                                .size(px(12.))
                                .text_color(theme.brand),
                        )
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text)
                                .child(custom_id.clone()),
                        ),
                );
            }

            harness_box = harness_box.child(models_wrap);

            if let Some(input_entity) = manual_input {
                harness_box = harness_box.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .child(Input::new(input_entity).text_size(px(theme.typo.caption_size))),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!(
                                    "{id_prefix}-add-model-{}",
                                    harness.code()
                                )))
                                .h(px(28.))
                                .px(px(10.))
                                .rounded(theme.r_control)
                                .bg(theme.inset)
                                .border_1()
                                .border_color(theme.line_strong)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .active(|s| s.bg(theme.active))
                                .flex()
                                .items_center()
                                .flex_shrink_0()
                                .on_click(cx.listener(move |this, _, window, cx| match mode {
                                    GrantEditorMode::PairingGenerator => {
                                        this.add_manual_model_to_pairing_draft(harness, window, cx);
                                    }
                                    GrantEditorMode::InlinePeerEdit => {
                                        this.add_manual_model_to_editing_grant(harness, window, cx);
                                    }
                                }))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .child("添加模型"),
                                ),
                        ),
                );
            }
        }

        step2_body = step2_body.child(harness_box);
    }

    // Step 3: Capability Presets & Fine-Grained Switches
    let active_preset = PeerGrantPreset::detect(&draft.capabilities);
    let mut step3_body = div()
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
                        .child("Step 3 · 能力权限预设与细项"),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("{id_prefix}-toggle-custom-caps")))
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .on_click(cx.listener(move |this, _, _, cx| match mode {
                            GrantEditorMode::PairingGenerator => {
                                this.toggle_pairing_grant_custom_caps_expanded(cx);
                            }
                            GrantEditorMode::InlinePeerEdit => {
                                this.toggle_editing_grant_custom_caps_expanded(cx);
                            }
                        }))
                        .child(
                            svg()
                                .path(if draft.custom_caps_expanded {
                                    IconName::ChevronDown.path()
                                } else {
                                    IconName::ChevronRight.path()
                                })
                                .size(px(12.))
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_muted)
                                .child(if draft.custom_caps_expanded {
                                    "收起细粒度开关"
                                } else {
                                    "展开细粒度开关"
                                }),
                        ),
                ),
        )
        .child(
            render_segmented_tray(theme).children(
                PeerGrantPreset::ALL
                    .into_iter()
                    .enumerate()
                    .map(|(p_idx, preset)| {
                        render_choice_pill(
                            SharedString::from(format!("{id_prefix}-preset-{p_idx}")),
                            preset.label(),
                            active_preset == Some(preset),
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| match mode {
                            GrantEditorMode::PairingGenerator => {
                                this.apply_pairing_grant_preset(preset, cx);
                            }
                            GrantEditorMode::InlinePeerEdit => {
                                this.apply_editing_grant_preset(preset, cx);
                            }
                        }))
                    }),
            ),
        )
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_faint)
                .child(match active_preset {
                    Some(p) => p.description(),
                    None => "当前为自定义权限组合（已在细粒度开关中微调）",
                }),
        );

    if draft.custom_caps_expanded {
        let mut groups_col = div()
            .p(px(9.))
            .rounded(theme.r_control)
            .bg(theme.panel)
            .border_1()
            .border_color(theme.line)
            .flex()
            .flex_col()
            .gap(px(8.));

        for (g_idx, (group_name, items)) in CAPABILITY_GROUPS.iter().enumerate() {
            let mut items_wrap = div().flex().flex_row().flex_wrap().gap(px(6.));
            for (c_idx, &(cap, label)) in items.iter().enumerate() {
                let enabled = draft.capabilities.has(cap);
                items_wrap = items_wrap.child(
                    div()
                        .id(SharedString::from(format!(
                            "{id_prefix}-cap-{g_idx}-{c_idx}"
                        )))
                        .h(px(26.))
                        .px(px(8.))
                        .rounded(theme.r_chip)
                        .cursor_pointer()
                        .bg(if enabled { theme.active } else { theme.inset })
                        .border_1()
                        .border_color(if enabled { theme.brand } else { theme.line })
                        .hover(|s| s.bg(theme.hover))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.))
                        .on_click(cx.listener(move |this, _, _, cx| match mode {
                            GrantEditorMode::PairingGenerator => {
                                this.toggle_pairing_grant_capability(cap, cx);
                            }
                            GrantEditorMode::InlinePeerEdit => {
                                this.toggle_editing_grant_capability(cap, cx);
                            }
                        }))
                        .child(
                            svg()
                                .path(if enabled {
                                    IconName::SquareCheck.path()
                                } else {
                                    IconName::Square.path()
                                })
                                .size(px(12.))
                                .text_color(if enabled {
                                    theme.brand
                                } else {
                                    theme.text_faint
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(if enabled {
                                    theme.text
                                } else {
                                    theme.text_muted
                                })
                                .child(label),
                        ),
                );
            }

            groups_col = groups_col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(5.))
                    .child(
                        div()
                            .font(theme.fonts.mono_font.clone())
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_faint)
                            .child(*group_name),
                    )
                    .child(items_wrap),
            );
        }

        step3_body = step3_body.child(groups_col);
    }

    div()
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(step1_body)
        .child(
            div()
                .pt(px(10.))
                .border_t_1()
                .border_color(theme.line.opacity(0.65))
                .child(step2_body),
        )
        .child(
            div()
                .pt(px(10.))
                .border_t_1()
                .border_color(theme.line.opacity(0.65))
                .child(step3_body),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_permissioned_pairing_card(
    theme: &GpuiTheme,
    snap: &SettingsSnapshot,
    window_view: &SettingsWindow,
    legacy_generate_expanded: bool,
    issued_legacy_code: Option<&IssuedPairingCode>,
    copied_key: Option<&str>,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let draft = window_view.pairing_grant_draft();
    let validation = draft.validate();
    let can_generate = validation.is_ok();
    let missing_hint = validation.err().map(|errs| errs.join("；"));
    let summary_text = draft.summary_line();
    let active_invite = snap.generated_permissioned_invite.as_ref();
    let invalidated_notice = window_view.permissioned_invite_invalidated_notice();
    let now_ms = unix_epoch_ms();
    let v2_copied = copied_key == Some("settings-peer-v2-code");
    let v1_copied = copied_key == Some("settings-peer-issued-code");

    render_section_card(theme, "生成分权限配对码（Discord 机器人式授权）")
        .child(
            render_hairline_panel(theme)
                .child(render_grant_scope_editor(
                    GrantEditorMode::PairingGenerator,
                    "settings-grant-gen",
                    theme,
                    snap,
                    draft,
                    window_view,
                    cx,
                ))
                // Real-time summary + generate bar
                .child(
                    div()
                        .pt(px(10.))
                        .border_t_1()
                        .border_color(theme.line)
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(10.))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .font(theme.fonts.mono_font.clone())
                                        .font_features(theme.tabular_nums())
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .truncate()
                                        .child(summary_text),
                                )
                                .child(
                                    div()
                                        .id("settings-btn-generate-permissioned-code")
                                        .h(px(30.))
                                        .px(px(12.))
                                        .rounded(theme.r_control)
                                        .bg(if can_generate { theme.ink } else { theme.panel })
                                        .border_1()
                                        .border_color(if can_generate {
                                            theme.ink
                                        } else {
                                            theme.line
                                        })
                                        .when(can_generate, |btn| {
                                            btn.cursor_pointer()
                                                .hover(|s| s.opacity(0.9))
                                                .active(|s| s.bg(theme.press_ink_bg()))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.generate_permissioned_pairing_code(cx);
                                                }))
                                        })
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(5.))
                                        .flex_shrink_0()
                                        .child(
                                            svg()
                                                .path(IconName::Sparkles.path())
                                                .size(px(12.))
                                                .text_color(if can_generate {
                                                    theme.ink_fg
                                                } else {
                                                    theme.text_ghost
                                                }),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.caption_size))
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(if can_generate {
                                                    theme.ink_fg
                                                } else {
                                                    theme.text_ghost
                                                })
                                                .child(if active_invite.is_some() {
                                                    "重新生成分权限配对码"
                                                } else {
                                                    "生成分权限配对码"
                                                }),
                                        ),
                                ),
                        )
                        .when_some(missing_hint, |col, hint| {
                            let pend_sig = theme.signal(SignalPriority::Pending);
                            col.child(
                                div()
                                    .px(px(9.))
                                    .py(px(6.))
                                    .rounded(theme.r_control)
                                    .bg(pend_sig.bg)
                                    .border_1()
                                    .border_color(pend_sig.border)
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(pend_sig.ink)
                                    .child(format!("生成前需补充：{hint}")),
                            )
                        })
                        .when(invalidated_notice && active_invite.is_none(), |col| {
                            let pend_sig = theme.signal(SignalPriority::Pending);
                            col.child(
                                div()
                                    .px(px(9.))
                                    .py(px(6.))
                                    .rounded(theme.r_control)
                                    .bg(pend_sig.bg)
                                    .border_1()
                                    .border_color(pend_sig.border)
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(pend_sig.ink)
                                    .child("权限勾选已修改，上一个分权限配对码已自动作废，请重新生成。"),
                            )
                        })
                        .when_some(active_invite, |col, inv| {
                            col.child(render_generated_v2_invite_box(
                                theme, inv, now_ms, v2_copied, cx,
                            ))
                        }),
                ),
        )
        // Secondary collapsible: Legacy sbpair1 pairing code (zero inbound grant)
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
                                        .path(if legacy_generate_expanded {
                                            IconName::ChevronDown.path()
                                        } else {
                                            IconName::ChevronRight.path()
                                        })
                                        .size(px(13.))
                                        .text_color(theme.text_muted),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text_muted)
                                        .child("兼容基础 sbpair1 配对码（配对后默认零入站授权）"),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .child(if legacy_generate_expanded {
                                    "收起"
                                } else {
                                    "展开"
                                }),
                        ),
                )
                .when(legacy_generate_expanded, |box_col| {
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
                                                .child(if issued_legacy_code.is_some() {
                                                    "重新生成 sbpair1 配对码"
                                                } else {
                                                    "生成 sbpair1 配对码"
                                                }),
                                        ),
                                )
                                .when_some(issued_legacy_code, |row, code| {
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
                        .when_some(issued_legacy_code, |col, issued| {
                            let full_code = issued.code.clone();
                            let preview = truncate_code_preview(&full_code);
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
                                        v1_copied,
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
}

fn truncate_code_preview(full_code: &str) -> String {
    if full_code.len() > 62 {
        format!(
            "{}…{}",
            &full_code[..40],
            &full_code[full_code.len() - 14..]
        )
    } else {
        full_code.to_string()
    }
}

fn render_qr_matrix_card(theme: &GpuiTheme, code: &str) -> impl IntoElement {
    match QrCode::encode(code.as_bytes()) {
        Ok(qr) => {
            let total_modules = qr.size() + QR_QUIET_ZONE_MODULES * 2;
            let module_px = (256.0_f32 / total_modules as f32).floor().clamp(2.0, 4.0);
            let canvas_px = total_modules as f32 * module_px;
            let qr_version = qr.version();
            let qr_size = qr.size();

            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.))
                .child(
                    div()
                        .w(px(canvas_px))
                        .h(px(canvas_px))
                        .rounded(theme.r_control)
                        .overflow_hidden()
                        .bg(rgb(0xFFFFFF))
                        .border_1()
                        .border_color(theme.line_strong)
                        .flex_shrink_0()
                        .child(
                            canvas(
                                |_, _, _| {},
                                move |bounds: Bounds<Pixels>, _, window: &mut Window, _| {
                                    window.paint_quad(fill(bounds, rgb(0xFFFFFF)));
                                    let x0 = f32::from(bounds.origin.x);
                                    let y0 = f32::from(bounds.origin.y);
                                    let w = f32::from(bounds.size.width);
                                    let h = f32::from(bounds.size.height);
                                    let total = (qr.size() + QR_QUIET_ZONE_MODULES * 2) as f32;
                                    if total <= 0.0 || w <= 0.0 || h <= 0.0 {
                                        return;
                                    }
                                    let cell = (w.min(h) / total).floor().max(1.0);
                                    let drawn = cell * total;
                                    let ox = x0 + ((w - drawn) * 0.5).floor();
                                    let oy = y0 + ((h - drawn) * 0.5).floor();
                                    let dark = rgb(0x000000);
                                    let n = qr.size();
                                    for y in 0..n {
                                        let mut x = 0usize;
                                        while x < n {
                                            if !qr.get(x, y) {
                                                x += 1;
                                                continue;
                                            }
                                            let run_start = x;
                                            while x < n && qr.get(x, y) {
                                                x += 1;
                                            }
                                            let run_len = x - run_start;
                                            let rect = Bounds::new(
                                                point(
                                                    px(ox + (QR_QUIET_ZONE_MODULES + run_start) as f32 * cell),
                                                    px(oy + (QR_QUIET_ZONE_MODULES + y) as f32 * cell),
                                                ),
                                                size(px(run_len as f32 * cell), px(cell)),
                                            );
                                            window.paint_quad(fill(rect, dark));
                                        }
                                    }
                                },
                            )
                            .size_full(),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child("移动端扫码配对"),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_muted)
                                .child("使用手机端 SchrodingerBox 扫描此二维码，或复制下方 sbpair2: 配对码手动粘贴完成首次加密登记。"),
                        )
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .child(format!("QR v{qr_version} · {qr_size}×{qr_size} · 静区 4 模块")),
                        ),
                )
        }
        Err(err) => div()
            .px(px(9.))
            .py(px(7.))
            .rounded(theme.r_control)
            .bg(theme.inset)
            .border_1()
            .border_color(theme.line)
            .text_size(px(theme.typo.caption_size))
            .text_color(theme.text_muted)
            .child(format!("配对码过长暂无法生成二维码，请直接复制下方文本：{err}")),
    }
}

fn render_generated_v2_invite_box(
    theme: &GpuiTheme,
    invite: &GeneratedPermissionedInvite,
    now_ms: i64,
    copied: bool,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let (countdown, expired) = format_pairing_countdown(invite.expires_at_ms, now_ms);
    let sig = theme.signal(if expired {
        SignalPriority::Error
    } else {
        SignalPriority::Success
    });
    let full_code = invite.code.clone();
    let preview = truncate_code_preview(&full_code);
    let cancel_invite_id = invite.invite_id.clone();
    let digest_short = prefix_12(&invite.grant_digest);

    div()
        .p(px(10.))
        .rounded(theme.r_control)
        .bg(theme.panel)
        .border_1()
        .border_color(sig.border)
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
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .px(px(6.))
                                .h(px(22.))
                                .rounded(theme.r_chip)
                                .bg(sig.bg)
                                .border_1()
                                .border_color(sig.border)
                                .flex()
                                .items_center()
                                .child(
                                    div()
                                        .font(theme.fonts.mono_font.clone())
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(sig.ink)
                                        .child(if expired {
                                            "sbpair2 已过期"
                                        } else {
                                            "sbpair2 生效中"
                                        }),
                                ),
                        )
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .child(format!("ID {} · 摘要 {digest_short}…", invite.invite_id)),
                        ),
                )
                .child(
                    div()
                        .font_features(theme.tabular_nums())
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(if expired {
                            theme.signal_error_ink
                        } else {
                            theme.text_muted
                        })
                        .child(countdown),
                ),
        )
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_muted)
                .child(invite.summary_text.clone()),
        )
        .when(!expired, |col| {
            col.child(render_qr_matrix_card(theme, &full_code))
        })
        .child(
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
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .flex_shrink_0()
                        .child(small_copy_button(
                            "settings-btn-copy-v2-pairing-code",
                            copied,
                            theme,
                            cx.listener(move |this, _, _, cx| {
                                this.copy_text_to_clipboard(
                                    "settings-peer-v2-code".into(),
                                    full_code.clone(),
                                    cx,
                                );
                            }),
                        ))
                        .child(
                            div()
                                .id("settings-btn-cancel-v2-invite")
                                .h(px(26.))
                                .px(px(8.))
                                .rounded(theme.r_chip)
                                .bg(theme.signal_error.opacity(0.12))
                                .border_1()
                                .border_color(theme.signal_error.opacity(0.42))
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.signal_error.opacity(0.2)))
                                .active(|s| s.bg(theme.press_danger_bg()))
                                .flex()
                                .items_center()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.cancel_permissioned_pairing_invite(
                                        cancel_invite_id.clone(),
                                        cx,
                                    );
                                }))
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.signal_error_ink)
                                        .child("取消此邀请码"),
                                ),
                        ),
                ),
        )
}

fn render_consume_pairing_card(
    theme: &GpuiTheme,
    consume_expanded: bool,
    pairing_input: &gpui::Entity<gpui_component::input::InputState>,
    raw_input: &str,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let now_ms = unix_epoch_ms();
    let preview = parse_pairing_code_preview(raw_input, now_ms);
    let can_submit = matches!(
        preview,
        PairingCodePreview::ValidV1 { expired: false, .. }
            | PairingCodePreview::ValidV2 { expired: false, .. }
    );

    render_section_card(theme, "输入配对码（配对并接入远端主机）").child(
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
                                    .child("粘贴 sbpair1: 建立桌面配对，或粘贴 sbpair2: 预览权限"),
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
                let mut col = box_col.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .child(Input::new(pairing_input).text_size(px(theme.typo.ui_size))),
                        )
                        .child(
                            div()
                                .id("settings-btn-submit-pairing-code")
                                .h(px(28.))
                                .px(px(12.))
                                .rounded(theme.r_control)
                                .bg(if can_submit { theme.ink } else { theme.panel })
                                .border_1()
                                .border_color(if can_submit { theme.ink } else { theme.line })
                                .when(can_submit, |btn| {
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
                                        .text_color(if can_submit {
                                            theme.ink_fg
                                        } else {
                                            theme.text_ghost
                                        })
                                        .child("确认配对"),
                                ),
                        ),
                );

                match preview {
                    PairingCodePreview::Empty => {
                        col = col.child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .child("粘贴后将实时在本地解析对端主机 ID、指纹前 12 位与授权摘要（绝不展示明文密钥）。"),
                        );
                    }
                    PairingCodePreview::Invalid { message } => {
                        let err_sig = theme.signal(SignalPriority::Error);
                        col = col.child(
                            div()
                                .px(px(9.))
                                .py(px(7.))
                                .rounded(theme.r_control)
                                .bg(err_sig.bg)
                                .border_1()
                                .border_color(err_sig.border)
                                .text_size(px(theme.typo.caption_size))
                                .text_color(err_sig.ink)
                                .child(message),
                        );
                    }
                    PairingCodePreview::ValidV2 {
                        invite_id,
                        host_id,
                        display_name,
                        fingerprint_prefix_12,
                        workspace_count,
                        harness_count,
                        model_count,
                        capability_summary,
                        grant_digest_prefix_12,
                        expires_at_ms,
                        expired,
                        has_relay,
                        endpoint_count,
                    } => {
                        let sig = theme.signal(if expired {
                            SignalPriority::Error
                        } else {
                            SignalPriority::Success
                        });
                        let (countdown, _) = format_pairing_countdown(expires_at_ms, now_ms);
                        let net_desc = match (endpoint_count > 0, has_relay) {
                            (true, true) => format!("{endpoint_count} 个直连端点 + Relay"),
                            (true, false) => format!("{endpoint_count} 个直连端点"),
                            (false, true) => "仅 Relay 隧道".to_string(),
                            (false, false) => "无预设地址".to_string(),
                        };
                        col = col.child(
                            div()
                                .p(px(10.))
                                .rounded(theme.r_control)
                                .bg(theme.panel)
                                .border_1()
                                .border_color(sig.border)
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
                                                .px(px(6.))
                                                .h(px(22.))
                                                .rounded(theme.r_chip)
                                                .bg(sig.bg)
                                                .border_1()
                                                .border_color(sig.border)
                                                .flex()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .text_size(px(theme.typo.caption_size))
                                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                                        .text_color(sig.ink)
                                                        .child(if expired {
                                                            "sbpair2 分权限邀请（已过期）"
                                                        } else {
                                                            "sbpair2 分权限邀请（本地核验通过）"
                                                        }),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .font_features(theme.tabular_nums())
                                                .text_size(px(theme.typo.caption_size))
                                                .text_color(if expired {
                                                    theme.signal_error_ink
                                                } else {
                                                    theme.text_muted
                                                })
                                                .child(countdown),
                                        ),
                                )
                                .child(render_kv_row(
                                    theme,
                                    "对方主机",
                                    format!("{display_name}（{host_id}）"),
                                    true,
                                ))
                                .child(render_kv_row(
                                    theme,
                                    "指纹前 12 位",
                                    format!("{fingerprint_prefix_12}… · 邀请 {invite_id}"),
                                    true,
                                ))
                                .child(render_kv_row(
                                    theme,
                                    "授权摘要",
                                    format!(
                                        "{workspace_count} 个工作区 · {harness_count} 个引擎 · {model_count} 个模型 · {capability_summary}"
                                    ),
                                    false,
                                ))
                                .child(render_kv_row(
                                    theme,
                                    "授权摘要哈希 / 链路",
                                    format!("{grant_digest_prefix_12}… · {net_desc}"),
                                    true,
                                )),
                        );
                    }
                    PairingCodePreview::ValidV1 {
                        host_id,
                        display_name,
                        fingerprint_prefix_12,
                        expires_at_ms,
                        expired,
                        has_relay,
                        endpoint_count,
                    } => {
                        let sig = theme.signal(if expired {
                            SignalPriority::Error
                        } else {
                            SignalPriority::Idle
                        });
                        let (countdown, _) = format_pairing_countdown(expires_at_ms, now_ms);
                        let net_desc = match (endpoint_count > 0, has_relay) {
                            (true, true) => format!("{endpoint_count} 个直连端点 + Relay"),
                            (true, false) => format!("{endpoint_count} 个直连端点"),
                            (false, true) => "仅 Relay 隧道".to_string(),
                            (false, false) => "无预设地址".to_string(),
                        };
                        col = col.child(
                            div()
                                .p(px(10.))
                                .rounded(theme.r_control)
                                .bg(theme.panel)
                                .border_1()
                                .border_color(sig.border)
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
                                                .px(px(6.))
                                                .h(px(22.))
                                                .rounded(theme.r_chip)
                                                .bg(sig.bg)
                                                .border_1()
                                                .border_color(sig.border)
                                                .flex()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .text_size(px(theme.typo.caption_size))
                                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                                        .text_color(sig.ink)
                                                        .child(if expired {
                                                            "sbpair1 基础配对码（已过期）"
                                                        } else {
                                                            "sbpair1 基础配对码（默认零入站授权）"
                                                        }),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .font_features(theme.tabular_nums())
                                                .text_size(px(theme.typo.caption_size))
                                                .text_color(if expired {
                                                    theme.signal_error_ink
                                                } else {
                                                    theme.text_muted
                                                })
                                                .child(countdown),
                                        ),
                                )
                                .child(render_kv_row(
                                    theme,
                                    "对方主机",
                                    format!("{display_name}（{host_id}）"),
                                    true,
                                ))
                                .child(render_kv_row(
                                    theme,
                                    "指纹前 12 位 / 链路",
                                    format!("{fingerprint_prefix_12}… · {net_desc}"),
                                    true,
                                )),
                        );
                    }
                }
                col
            }),
    )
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

fn render_peer_grant_status_badge(
    theme: &GpuiTheme,
    grant: Option<&PeerPermissionGrant>,
    now_ms: i64,
) -> impl IntoElement {
    let (sig_priority, badge_label, meta_text) = match grant {
        None => (
            SignalPriority::Pending,
            "零授权（默认拒绝）".to_string(),
            None,
        ),
        Some(g) if g.revoked_at_ms.is_some() => {
            (SignalPriority::Error, "已撤权".to_string(), None)
        }
        Some(g) if g.expires_at_ms.is_some_and(|exp| now_ms >= exp) => (
            SignalPriority::Error,
            format!("授权已过期 v{}", g.version),
            None,
        ),
        Some(g) => {
            let rw_tag = peer_grant_read_write_tag(&g.capabilities);
            (
                SignalPriority::Success,
                format!("已授权 v{}", g.version),
                Some(format!(
                    "{} 工作区 · {} 引擎 · {}",
                    g.allowed_workspace_ids.len(),
                    g.allowed_harnesses.len(),
                    rw_tag
                )),
            )
        }
    };
    let sig = theme.signal(sig_priority);

    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(6.))
        .child(
            div()
                .h(px(22.))
                .px(px(7.))
                .rounded(theme.r_chip)
                .bg(sig.bg)
                .border_1()
                .border_color(sig.border)
                .flex()
                .items_center()
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(sig.ink)
                        .child(badge_label),
                ),
        )
        .when_some(meta_text, |row, meta| {
            row.child(
                div()
                    .font(theme.fonts.mono_font.clone())
                    .text_size(px(theme.typo.caption_size))
                    .text_color(theme.text_muted)
                    .child(meta),
            )
        })
}

fn render_paired_peers_card(
    theme: &GpuiTheme,
    snap: &SettingsSnapshot,
    window_view: &SettingsWindow,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let now_ms = unix_epoch_ms();
    let active_grant_count = snap
        .peer_grants
        .iter()
        .filter(|g| g.revoked_at_ms.is_none() && g.expires_at_ms.is_none_or(|exp| now_ms < exp))
        .count();

    let mut peers_card = render_section_card(theme, "已配对节点列表与入站权限管理").child(
        render_kv_row(
            theme,
            "已配对 / 已授权",
            format!("{} 台主机 · {} 个生效入站授权", snap.paired_peers.len(), active_grant_count),
            true,
        ),
    );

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
                .child("暂无已配对主机。在上方「输入配对码」粘贴对端配对码建立 mTLS 信任后，可在此精细编辑每个节点的入站权限。"),
        );
        return peers_card;
    }

    for (idx, peer) in snap.paired_peers.iter().enumerate() {
        let status = snap.peer_status_for(peer);
        let peer_state = snap.peer_statuses.get(&peer.host_id);
        let transport = peer_state.and_then(|s| s.transport).unwrap_or_else(|| {
            if peer.endpoints.iter().any(|ep| !ep.trim().is_empty()) {
                workbench_core::model::PeerTransportKind::TailscaleDirect
            } else {
                workbench_core::model::PeerTransportKind::Relay
            }
        });
        let last_error = snap.peer_last_error_for(&peer.host_id);
        let short_fp = format_short_fingerprint(&peer.cert_sha256);
        let grant = snap.peer_grant_for(&peer.host_id);
        let has_active_grant = grant.is_some_and(|g| g.revoked_at_ms.is_none());
        let is_editing = window_view.editing_grant_peer_id() == Some(peer.host_id.as_str());

        let host_refresh = peer.host_id.clone();
        let host_edit_grant = peer.host_id.clone();
        let host_revoke_grant = peer.host_id.clone();
        let host_revoke = peer.host_id.clone();
        let host_unpair = peer.host_id.clone();
        let display_unpair = peer.display_name.clone();
        let next_revoked = !peer.revoked;

        let has_error_state = matches!(
            status,
            PeerConnectionStatus::Offline | PeerConnectionStatus::Revoked
        ) || last_error.is_some();
        let lock_progress = window_view.peer_lock_progress(&peer.host_id);

        let mut peer_row = div()
            .id(SharedString::from(format!("settings-peer-row-{idx}")))
            .p(px(10.))
            .rounded(theme.r_control)
            .bg(theme.inset)
            .when(has_error_state, |row| {
                row.border_2().border_color(theme.signal_error)
            })
            .when(!has_error_state, |row| {
                row.border_1().border_color(if is_editing {
                    theme.line_strong
                } else {
                    theme.line
                })
            })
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
                            .flex_wrap()
                            .items_center()
                            .gap(px(5.))
                            .flex_shrink_0()
                            .when(!peer.revoked, |actions| {
                                actions.child(
                                    div()
                                        .id(("settings-edit-peer-grant", idx))
                                        .h(px(28.))
                                        .px(px(9.))
                                        .rounded(theme.r_chip)
                                        .bg(if is_editing { theme.active } else { theme.panel })
                                        .border_1()
                                        .border_color(if is_editing {
                                            theme.brand
                                        } else {
                                            theme.line_strong
                                        })
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .active(|s| s.bg(theme.active))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(4.))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.toggle_edit_peer_grant(
                                                host_edit_grant.clone(),
                                                window,
                                                cx,
                                            );
                                        }))
                                        .child(
                                            svg()
                                                .path(IconName::SlidersHorizontal.path())
                                                .size(px(11.))
                                                .text_color(if is_editing {
                                                    theme.brand
                                                } else {
                                                    theme.text_muted
                                                }),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.caption_size))
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(theme.text)
                                                .child(if is_editing {
                                                    "收起权限"
                                                } else {
                                                    "管理权限"
                                                }),
                                        ),
                                )
                            })
                            .when(has_active_grant, |actions| {
                                actions.child(
                                    div()
                                        .id(("settings-revoke-peer-grant", idx))
                                        .h(px(28.))
                                        .px(px(9.))
                                        .rounded(theme.r_chip)
                                        .bg(theme.panel)
                                        .border_1()
                                        .border_color(theme.signal_pending.opacity(0.55))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .active(|s| s.bg(theme.active))
                                        .flex()
                                        .items_center()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.revoke_peer_grant(
                                                host_revoke_grant.clone(),
                                                cx,
                                            );
                                        }))
                                        .child(
                                            div()
                                                .text_size(px(theme.typo.caption_size))
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(theme.signal_pending_ink)
                                                .child("撤销授权"),
                                        ),
                                )
                            })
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
            // Inbound grant status badge + host fingerprint metadata
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(render_peer_grant_status_badge(theme, grant, now_ms))
                    .child(
                        div()
                            .font(theme.fonts.mono_font.clone())
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_faint)
                            .truncate()
                            .child(format!("{} · {}", peer.host_id, short_fp)),
                    ),
            )
            .when_some(last_error.map(str::to_string), |col, err| {
                col.child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.signal_error_ink)
                        .truncate()
                        .child(format!("连接异常：{err}")),
                )
            });

        if is_editing {
            let edit_draft = window_view.editing_grant_draft();
            let edit_validation = edit_draft.validate();
            let can_save = edit_validation.is_ok();
            let missing_hint = edit_validation.err().map(|errs| errs.join("；"));
            let expected_ver = window_view.editing_grant_expected_version();
            let edit_error = window_view.editing_grant_error().map(str::to_string);

            peer_row = peer_row.child(
                div()
                    .mt(px(4.))
                    .p(px(12.))
                    .rounded(theme.r_control)
                    .bg(theme.bg)
                    .border_1()
                    .border_color(theme.line_strong)
                    .flex()
                    .flex_col()
                    .gap(px(10.))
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
                                    .child(format!("编辑「{}」入站权限", peer.display_name)),
                            )
                            .child(
                                div()
                                    .font(theme.fonts.mono_font.clone())
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_faint)
                                    .child(if expected_ver == 0 {
                                        "新建授权（v0 → v1）".to_string()
                                    } else {
                                        format!("基线版本 v{expected_ver}")
                                    }),
                            ),
                    )
                    .when_some(edit_error, |col, err| {
                        let err_sig = theme.signal(SignalPriority::Error);
                        col.child(
                            div()
                                .px(px(9.))
                                .py(px(7.))
                                .rounded(theme.r_control)
                                .bg(err_sig.bg)
                                .border_1()
                                .border_color(err_sig.border)
                                .text_size(px(theme.typo.caption_size))
                                .text_color(err_sig.ink)
                                .child(err),
                        )
                    })
                    .child(render_grant_scope_editor(
                        GrantEditorMode::InlinePeerEdit,
                        "settings-edit-grant",
                        theme,
                        snap,
                        edit_draft,
                        window_view,
                        cx,
                    ))
                    .when_some(missing_hint, |col, hint| {
                        let pend_sig = theme.signal(SignalPriority::Pending);
                        col.child(
                            div()
                                .px(px(9.))
                                .py(px(6.))
                                .rounded(theme.r_control)
                                .bg(pend_sig.bg)
                                .border_1()
                                .border_color(pend_sig.border)
                                .text_size(px(theme.typo.caption_size))
                                .text_color(pend_sig.ink)
                                .child(format!("保存前需补充：{hint}")),
                        )
                    })
                    .child(
                        div()
                            .pt(px(8.))
                            .border_t_1()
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
                                    .text_color(theme.text_muted)
                                    .truncate()
                                    .child(edit_draft.summary_line()),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.))
                                    .flex_shrink_0()
                                    .child(
                                        div()
                                            .id("settings-btn-cancel-edit-peer-grant")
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
                                            .items_center()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.close_edit_peer_grant(cx);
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
                                            .id("settings-btn-save-peer-grant")
                                            .h(px(28.))
                                            .px(px(12.))
                                            .rounded(theme.r_control)
                                            .bg(if can_save { theme.ink } else { theme.panel })
                                            .border_1()
                                            .border_color(if can_save {
                                                theme.ink
                                            } else {
                                                theme.line
                                            })
                                            .when(can_save, |btn| {
                                                btn.cursor_pointer()
                                                    .hover(|s| s.opacity(0.9))
                                                    .active(|s| s.bg(theme.press_ink_bg()))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.save_editing_peer_grant(cx);
                                                    }))
                                            })
                                            .flex()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_size(px(theme.typo.caption_size))
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .text_color(if can_save {
                                                        theme.ink_fg
                                                    } else {
                                                        theme.text_ghost
                                                    })
                                                    .child("保存权限"),
                                            ),
                                    ),
                            ),
                    ),
            );
        }

        peers_card = peers_card.child(peer_row);
    }

    peers_card
}

fn render_shared_summary_card(
    theme: &GpuiTheme,
    snap: &SettingsSnapshot,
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

/// Fixed-width (`86 DIP`) host status badge in Settings `Peers` with optional 200ms short lock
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

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_core::peer::HostIdentity;
    use workbench_core::peer::grant::{
        PAIRING_V2_VERSION, PairingV2Payload, PairingV2Summary, encode_pairing_v2_code,
        generate_pairing_v2_secret_hex,
    };

    #[test]
    fn wo_119a2_grant_presets_map_exact_capabilities_and_detect_custom() {
        let ro = PeerGrantPreset::ReadOnly.capabilities();
        assert_eq!(ro, PeerCapabilities::read_only());
        assert_eq!(PeerGrantPreset::detect(&ro), Some(PeerGrantPreset::ReadOnly));
        assert_eq!(capability_preset_label(&ro), "只读浏览");
        assert_eq!(peer_grant_read_write_tag(&ro), "只读");
        assert!(!ro.allow_send);
        assert!(!ro.allow_resolve_approval);

        let collab = PeerGrantPreset::Collaborate.capabilities();
        assert_eq!(
            PeerGrantPreset::detect(&collab),
            Some(PeerGrantPreset::Collaborate)
        );
        assert_eq!(capability_preset_label(&collab), "协作对话");
        assert_eq!(peer_grant_read_write_tag(&collab), "读写");
        assert!(collab.allow_create_thread);
        assert!(collab.allow_send);
        assert!(collab.allow_steer);
        assert!(collab.allow_stop);
        assert!(!collab.allow_resolve_approval);
        assert!(!collab.allow_answer_question);

        let adv = PeerGrantPreset::AdvancedApproval.capabilities();
        assert_eq!(
            PeerGrantPreset::detect(&adv),
            Some(PeerGrantPreset::AdvancedApproval)
        );
        assert_eq!(capability_preset_label(&adv), "高级审批");
        assert_eq!(peer_grant_read_write_tag(&adv), "读写");
        assert!(adv.allow_resolve_approval);
        assert!(adv.allow_answer_question);
        assert!(adv.allow_read_files);
        assert!(adv.allow_read_diff);

        let mut custom = ro.clone();
        toggle_capability_bit(&mut custom, PeerCapabilityKind::Upload);
        assert_eq!(PeerGrantPreset::detect(&custom), None);
        assert_eq!(capability_preset_label(&custom), "自定义权限");
        assert_eq!(peer_grant_read_write_tag(&custom), "读写");
    }

    #[test]
    fn wo_119a2_grant_draft_validation_blocks_empty_workspace_or_models_and_accepts_valid() {
        let mut draft = PeerGrantDraftState::default();
        assert!(draft.validate().is_err(), "empty draft must be rejected");

        // Workspace only -> still missing harness/models.
        draft.toggle_workspace("sws-alpha");
        let errs_no_harness = draft.validate().expect_err("missing harness must fail");
        assert!(errs_no_harness.iter().any(|e| e.contains("引擎")));

        // Select harness with empty catalog -> missing models.
        draft.toggle_harness(HarnessKind::Codex, &[]);
        let errs_no_model = draft.validate().expect_err("missing models must fail");
        assert!(errs_no_model.iter().any(|e| e.contains("模型")));

        // Add valid model -> passes both local and Core validation.
        draft
            .add_manual_model(HarnessKind::Codex, "gpt-5.4")
            .expect("valid manual model");
        let validated = draft.validate().expect("complete draft must pass");
        assert_eq!(validated.allowed_workspace_ids, vec!["sws-alpha"]);
        assert_eq!(validated.allowed_harnesses, vec![HarnessKind::Codex]);
        assert_eq!(
            validated.allowed_models.get(&HarnessKind::Codex),
            Some(&vec!["gpt-5.4".to_string()])
        );
        assert_eq!(
            draft.summary_line(),
            "已选 1 个工作区 · 1 个引擎 · 1 个模型 · 只读浏览"
        );

        // Removing workspace again must fail.
        draft.toggle_workspace("sws-alpha");
        let errs_empty_ws = draft.validate().expect_err("empty workspace must fail");
        assert!(errs_empty_ws.iter().any(|e| e.contains("工作区")));
    }

    #[test]
    fn wo_119a2_pairing_code_preview_parses_wbpair2_without_leaking_secret_and_rejects_invalid() {
        let host = HostIdentity::generate_ephemeral().expect("host identity");
        let secret = generate_pairing_v2_secret_hex().expect("secret");
        let mut allowed_models = BTreeMap::new();
        allowed_models.insert(HarnessKind::Codex, vec!["gpt-5.4".into()]);
        allowed_models.insert(HarnessKind::Agy, vec!["gemini-2.5-pro".into()]);
        let draft = PeerGrantDraft {
            allowed_workspace_ids: vec!["sws-alpha".into(), "sws-beta".into()],
            allowed_harnesses: vec![HarnessKind::Codex, HarnessKind::Agy],
            allowed_models,
            capabilities: PeerGrantPreset::Collaborate.capabilities(),
            expires_at_ms: None,
        };
        let expires_at_ms = 1_900_000_000_000_i64;
        let payload = PairingV2Payload {
            version: PAIRING_V2_VERSION,
            invite_id: "inv-preview-1".into(),
            secret: secret.clone(),
            issuer_host_id: host.host_id().to_string(),
            issuer_display_name: "Build Studio".into(),
            issuer_fp: host.cert_sha256().to_string(),
            endpoints: vec!["100.64.0.10:41234".into()],
            relay_url: Some("wss://relay.example.com/ws".into()),
            expires_at_ms,
            summary: PairingV2Summary::from_draft(&draft),
            grant_digest: draft.digest_hex(),
        };
        let code = encode_pairing_v2_code(&payload).expect("encode sbpair2");
        assert!(code.starts_with(PAIRING_V2_PREFIX));

        // Legacy wbpair2: prefix remains accepted by preview parser.
        let legacy_code = format!(
            "{LEGACY_PAIRING_V2_PREFIX}{}",
            code.strip_prefix(PAIRING_V2_PREFIX).unwrap()
        );
        assert!(matches!(
            parse_pairing_code_preview(&legacy_code, expires_at_ms - 60_000),
            PairingCodePreview::ValidV2 { expired: false, .. }
        ));

        // Valid unexpired preview.
        let preview = parse_pairing_code_preview(&code, expires_at_ms - 60_000);
        let debug_str = format!("{preview:?}");
        assert!(
            !debug_str.contains(&secret),
            "preview must never contain plaintext secret"
        );
        match preview {
            PairingCodePreview::ValidV2 {
                invite_id,
                host_id,
                display_name,
                fingerprint_prefix_12,
                workspace_count,
                harness_count,
                model_count,
                capability_summary,
                expired,
                has_relay,
                endpoint_count,
                ..
            } => {
                assert_eq!(invite_id, "inv-preview-1");
                assert_eq!(host_id, host.host_id());
                assert_eq!(display_name, "Build Studio");
                assert_eq!(fingerprint_prefix_12.len(), 12);
                assert!(host.cert_sha256().starts_with(&fingerprint_prefix_12));
                assert_eq!(workspace_count, 2);
                assert_eq!(harness_count, 2);
                assert_eq!(model_count, 2);
                assert!(capability_summary.contains("浏览"));
                assert!(capability_summary.contains("执行"));
                assert!(!expired);
                assert!(has_relay);
                assert_eq!(endpoint_count, 1);
            }
            other => panic!("expected ValidV2 preview, got {other:?}"),
        }

        // Expired preview flips expired flag.
        let expired_preview = parse_pairing_code_preview(&code, expires_at_ms + 1);
        assert!(matches!(
            expired_preview,
            PairingCodePreview::ValidV2 { expired: true, .. }
        ));

        // Empty input returns Empty.
        assert_eq!(
            parse_pairing_code_preview("   ", 1_000),
            PairingCodePreview::Empty
        );

        // Invalid prefix / corrupted payload return clear Chinese errors.
        for bad in [
            "random-invalid-code",
            "sbpair2:!!!not-base64!!!",
            "wbpair2:!!!not-base64!!!",
            "sbpair1:e30",
            "wbpair1:e30",
        ] {
            match parse_pairing_code_preview(bad, 1_000) {
                PairingCodePreview::Invalid { message } => {
                    assert!(!message.trim().is_empty(), "error message must not be empty");
                }
                other => panic!("expected Invalid for `{bad}`, got {other:?}"),
            }
        }
    }
}
