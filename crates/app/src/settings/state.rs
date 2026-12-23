use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use gpui_kit_assets::IconName;
use workbench_core::command::CoreEvent;
use workbench_core::lifecycle::ProcessReclaimReport;
use workbench_core::model::{
    AgyQuotaSnapshot, ArchivedThreadRecord, CodexRateLimitsSnapshot, HarnessKind,
    LongSessionPolicyConfig, MemoryReadings, ModelOption, PeerConnectionStatus, PeerTransportKind,
    SlashPromptTemplate, WorkbenchStore, WorkspaceProject,
};
use workbench_core::peer::grant::{PeerPermissionGrant, decode_pairing_v2_code};
use workbench_core::peer::{
    HostIdentitySummary, IssuedPairingCode, PairedPeerRecord, SharedWorkspaceRecord,
};
use workbench_core::theme::ThemeMode;

use crate::window::format_window_title;

/// Top-level navigation groups in the secondary Settings window (`V4-22`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingsGroup {
    Preferences,
    Management,
    Diagnostics,
}

impl SettingsGroup {
    pub const ALL: [Self; 3] = [Self::Preferences, Self::Management, Self::Diagnostics];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Preferences => "偏好设置",
            Self::Management => "管理",
            Self::Diagnostics => "诊断",
        }
    }

    pub const fn sections(self) -> &'static [SettingsSection] {
        match self {
            Self::Preferences => &[
                SettingsSection::Appearance,
                SettingsSection::Engines,
                SettingsSection::Background,
            ],
            Self::Management => &[
                SettingsSection::Workspaces,
                SettingsSection::Archived,
                SettingsSection::Peers,
            ],
            Self::Diagnostics => &[SettingsSection::Usage, SettingsSection::Monitor],
        }
    }
}

/// All 8 sections across 3 groups inside the independent Settings window (`V4-22` / `WO-007`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum SettingsSection {
    #[default]
    Appearance,
    Engines,
    Background,
    Workspaces,
    Archived,
    Peers,
    Usage,
    Monitor,
}

impl SettingsSection {
    pub const ALL: [Self; 8] = [
        Self::Appearance,
        Self::Engines,
        Self::Background,
        Self::Workspaces,
        Self::Archived,
        Self::Peers,
        Self::Usage,
        Self::Monitor,
    ];

    pub const fn key(self) -> &'static str {
        match self {
            Self::Appearance => "appearance",
            Self::Engines => "engines",
            Self::Background => "background",
            Self::Workspaces => "workspaces",
            Self::Archived => "archived",
            Self::Peers => "peers",
            Self::Usage => "usage",
            Self::Monitor => "monitor",
        }
    }

    pub const fn nav_element_id(self) -> &'static str {
        match self {
            Self::Appearance => "settings-nav-appearance",
            Self::Engines => "settings-nav-engines",
            Self::Background => "settings-nav-background",
            Self::Workspaces => "settings-nav-workspaces",
            Self::Archived => "settings-nav-archived",
            Self::Peers => "settings-nav-peers",
            Self::Usage => "settings-nav-usage",
            Self::Monitor => "settings-nav-monitor",
        }
    }

    #[allow(dead_code)]
    pub fn from_key(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "appearance" => Some(Self::Appearance),
            "engines" => Some(Self::Engines),
            "background" => Some(Self::Background),
            "workspaces" => Some(Self::Workspaces),
            "archived" => Some(Self::Archived),
            "peers" => Some(Self::Peers),
            "usage" => Some(Self::Usage),
            "monitor" => Some(Self::Monitor),
            _ => None,
        }
    }

    pub const fn group(self) -> SettingsGroup {
        match self {
            Self::Appearance | Self::Engines | Self::Background => SettingsGroup::Preferences,
            Self::Workspaces | Self::Archived | Self::Peers => SettingsGroup::Management,
            Self::Usage | Self::Monitor => SettingsGroup::Diagnostics,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Appearance => "外观与动效",
            Self::Engines => "引擎与模板",
            Self::Background => "后台与托盘",
            Self::Workspaces => "工作区",
            Self::Archived => "已归档",
            Self::Peers => "多主机与中继",
            Self::Usage => "用量统计",
            Self::Monitor => "运行监控",
        }
    }

    pub const fn subtitle(self) -> &'static str {
        match self {
            Self::Appearance => "主题模式、字体栈与低干扰动效偏好",
            Self::Engines => "Codex / Pi / agy 引擎状态与 `/` 提示词模板",
            Self::Background => "关闭主窗策略、后台驻留与系统托盘行为",
            Self::Workspaces => "本地项目目录与 Git Worktree 隔离策略",
            Self::Archived => "查看与恢复已归档的本地会话及其嵌套子会话",
            Self::Peers => "本机身份、配对主机、共享工作区与云端 Relay",
            Self::Usage => "Token 消耗、费用趋势与多维明细",
            Self::Monitor => "进程内存遥测、Job Object 子进程与空闲回收状态",
        }
    }

    pub const fn scope_note(self) -> &'static str {
        match self {
            Self::Appearance => "生效范围：立即应用到主窗与设置窗，并写入本机偏好文件",
            Self::Engines => "生效范围：默认引擎/模型/思考仅作用于后续新建会话，不影响历史会话",
            Self::Background => {
                if cfg!(windows) {
                    "生效范围：Windows 支持托盘驻留；关闭主窗策略即时生效"
                } else {
                    "生效范围：当前平台关闭主窗将直接退出应用（无系统托盘常驻）"
                }
            }
            Self::Workspaces => "生效范围：工作区目录与 Worktree 策略即时生效于后续新建与隔离会话",
            Self::Archived => "生效范围：恢复操作立即将归档会话还原至本地列表",
            Self::Peers => "生效范围：配对与共享配置立即生效；中继地址修改后需重新连接生效",
            Self::Usage => "统计本机原生会话日志，费用按模型价目表估算，仅供参考",
            Self::Monitor => "生效范围：仅在查看本页时采样实时内存与子进程遥测",
        }
    }

    pub fn window_title(self) -> String {
        format_window_title(self.label())
    }

    pub const fn icon(self) -> IconName {
        match self {
            Self::Appearance => IconName::Palette,
            Self::Engines => IconName::Cpu,
            Self::Background => IconName::Layers,
            Self::Workspaces => IconName::Folder,
            Self::Archived => IconName::Inbox,
            Self::Peers => IconName::Server,
            Self::Usage => IconName::Gauge,
            Self::Monitor => IconName::Activity,
        }
    }
}

/// Layout constants shared between `settings-nav-rail` rendering and [`settings_nav_indicator_y`].
pub const SETTINGS_NAV_GROUP_HEADER_HEIGHT: f32 = 26.0;
pub const SETTINGS_NAV_GROUP_INNER_GAP: f32 = 4.0;
pub const SETTINGS_NAV_ITEM_HEIGHT: f32 = 32.0;
pub const SETTINGS_NAV_GROUP_OUTER_GAP: f32 = 14.0;

/// Exact Y offset (DIP) of each section item inside `settings-nav-rail`'s inner container (`V4-12`).
///
/// Layout constants: group header `26 DIP`, group internal gap `4 DIP`, item `32 DIP`, inter-group gap `14 DIP`.
pub const fn settings_nav_indicator_y(section: SettingsSection) -> f32 {
    match section {
        SettingsSection::Appearance => 30.0,
        SettingsSection::Engines => 66.0,
        SettingsSection::Background => 102.0,
        SettingsSection::Workspaces => 178.0,
        SettingsSection::Archived => 214.0,
        SettingsSection::Peers => 250.0,
        SettingsSection::Usage => 326.0,
        SettingsSection::Monitor => 362.0,
    }
}

/// Outcome of applying an async confirmation or external update to [`DraftFieldGuard`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftSyncOutcome {
    /// Draft matched the confirmed value; dirty flag cleared cleanly.
    ConfirmedMatchesDraft,
    /// User edited the draft further while an older submit was in flight; local draft preserved.
    PreservedLocalEdits,
}

/// Explicit per-field persistence state derived from [`DraftFieldGuard`] (`005` / E6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldSaveStatus {
    Clean,
    Unsaved,
    Saving,
    Saved,
    Failed(String),
    SessionOnly,
}

impl FieldSaveStatus {
    pub fn label(&self) -> String {
        match self {
            Self::Clean => "已同步".into(),
            Self::Unsaved => "未保存".into(),
            Self::Saving => "保存中…".into(),
            Self::Saved => "已保存".into(),
            Self::Failed(err) => format!("保存失败：{err}"),
            Self::SessionOnly => "仅本次生效".into(),
        }
    }
}

/// Guards an editable Settings input field against async save acknowledgements or external
/// snapshot refreshes overwriting newer local user edits (`V4-24`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftFieldGuard<T> {
    confirmed: T,
    draft: T,
    dirty: bool,
    pending_submit: Option<T>,
}

impl<T: Clone + PartialEq> DraftFieldGuard<T> {
    pub fn new(initial: T) -> Self {
        Self {
            confirmed: initial.clone(),
            draft: initial,
            dirty: false,
            pending_submit: None,
        }
    }

    pub fn draft(&self) -> &T {
        &self.draft
    }

    #[cfg(test)]
    pub fn confirmed(&self) -> &T {
        &self.confirmed
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn has_pending_submit(&self) -> bool {
        self.pending_submit.is_some()
    }

    /// Records a local edit made by the user in the Settings window.
    pub fn on_user_edit(&mut self, next_draft: T) {
        self.draft = next_draft;
        self.dirty = self.draft != self.confirmed || self.pending_submit.is_some();
    }

    /// Marks the current local draft as submitted to `CoreRuntime` awaiting async receipt.
    pub fn begin_submit(&mut self) -> T {
        let submitted = self.draft.clone();
        self.pending_submit = Some(submitted.clone());
        submitted
    }

    /// Marks an explicit `submitted` value as in-flight while preserving any newer local draft.
    #[allow(dead_code)]
    pub fn mark_submitted(&mut self, submitted: T) {
        self.pending_submit = Some(submitted);
        self.dirty = self.draft != self.confirmed || self.pending_submit.is_some();
    }

    /// Clears the in-flight marker on error while keeping the user's draft intact for retry.
    pub fn on_submit_failed(&mut self) {
        self.pending_submit = None;
        self.dirty = self.draft != self.confirmed;
    }

    /// Applies an authoritative async save receipt (`ack_value`).
    ///
    /// Strictly verifies whether `draft` still equals `ack_value`; if the user continued typing
    /// after submitting, `draft` is NEVER overwritten.
    pub fn on_async_confirmed(&mut self, ack_value: &T) -> DraftSyncOutcome {
        self.confirmed = ack_value.clone();
        if self.pending_submit.as_ref() == Some(ack_value) {
            self.pending_submit = None;
        }
        if self.draft == *ack_value && self.pending_submit.is_none() {
            self.dirty = false;
            DraftSyncOutcome::ConfirmedMatchesDraft
        } else {
            self.dirty = self.draft != self.confirmed || self.pending_submit.is_some();
            DraftSyncOutcome::PreservedLocalEdits
        }
    }

    /// Applies an external snapshot/event update. Returns `Some(&T)` ONLY when safe to push into
    /// the UI `InputState` without clobbering active edits or in-flight submissions.
    pub fn on_external_update(&mut self, server_value: T) -> Option<&T> {
        if self.pending_submit.as_ref() == Some(&server_value) {
            let _ = self.on_async_confirmed(&server_value);
            return None;
        }
        self.confirmed = server_value.clone();
        if !self.dirty && self.pending_submit.is_none() {
            if self.draft != server_value {
                self.draft = server_value;
                return Some(&self.draft);
            }
            return None;
        }
        None
    }
}

/// Per-peer live connection status & active transport snapshot projected to Settings (`V4-26`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PeerHostStatusSnapshot {
    pub status: PeerConnectionStatus,
    pub transport: Option<PeerTransportKind>,
    pub last_error: Option<String>,
}

pub const WORKSPACE_HARNESS_PREFS_FILE: &str = "workspace-harness-preferences.txt";

/// Resolves the sidecar preference file storing per-workspace default Harness overrides alongside `db_path`.
pub fn workspace_harness_prefs_path_for_db(db_path: &Path) -> PathBuf {
    let dir = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    dir.join(WORKSPACE_HARNESS_PREFS_FILE)
}

/// Loads persisted per-workspace default Harness preferences (`project_id -> HarnessKind`).
pub fn load_project_default_harnesses(path: Option<&Path>) -> BTreeMap<String, HarnessKind> {
    let Some(path) = path else {
        return BTreeMap::new();
    };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((project_id, code)) = trimmed.split_once('=')
            && !project_id.trim().is_empty()
            && let Some(kind) = HarnessKind::from_code(code)
        {
            out.insert(project_id.trim().to_string(), kind);
        }
    }
    out
}

/// Persists per-workspace default Harness preferences atomically to disk.
pub fn persist_project_default_harnesses(
    path: &Path,
    prefs: &BTreeMap<String, HarnessKind>,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut body = String::new();
    for (project_id, kind) in prefs {
        let clean_id = project_id.replace(['\r', '\n', '='], "_");
        body.push_str(&clean_id);
        body.push('=');
        body.push_str(kind.code());
        body.push('\n');
    }
    std::fs::write(path, body)
}

pub(crate) fn extract_remote_error_host_id(operation: &str) -> Option<String> {
    for prefix in [
        "LoadRemoteHostThreads(",
        "OpenRemoteThread(",
        "RemoteThreadStream(",
        "SendRemoteThreadPrompt(",
    ] {
        if let Some(rest) = operation.strip_prefix(prefix)
            && let Some(inner) = rest.strip_suffix(')')
        {
            let host = inner.split('/').next().unwrap_or(inner).trim();
            if !host.is_empty() {
                return Some(host.to_string());
            }
        }
    }
    None
}

/// Latest generated `sbpair2:` permissioned pairing invite tracked by Settings (`WO-119A-2`/`WO-130`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedPermissionedInvite {
    pub invite_id: String,
    pub code: String,
    pub expires_at_ms: i64,
    pub grant_digest: String,
    pub summary_text: String,
}

/// Formats a human-readable non-leaking summary for an `sbpair2:` code without exposing its secret.
pub fn format_permissioned_invite_summary_from_code(code: &str) -> String {
    match decode_pairing_v2_code(code) {
        Ok(payload) => {
            let cap_label = if payload.summary.capability_tags.is_empty() {
                "无权限".to_string()
            } else {
                payload
                    .summary
                    .capability_tags
                    .iter()
                    .map(|tag| match tag.as_str() {
                        "browse" => "浏览",
                        "execute" => "执行",
                        "approve" => "审批",
                        other => other,
                    })
                    .collect::<Vec<_>>()
                    .join(" / ")
            };
            format!(
                "{} 个工作区 · {} 个引擎 · {} 个模型 · 权限：{}",
                payload.summary.workspace_count,
                payload.summary.harness_count,
                payload.summary.model_count,
                cap_label
            )
        }
        Err(_) => "已生成一次性分权限配对码".to_string(),
    }
}

/// Groups a flat model catalog by [`HarnessKind`] for direct lookup in Settings UI (`WO-119A-2`).
pub fn group_models_by_harness(models: &[ModelOption]) -> BTreeMap<HarnessKind, Vec<ModelOption>> {
    let mut map: BTreeMap<HarnessKind, Vec<ModelOption>> = BTreeMap::new();
    for model in models {
        map.entry(model.harness).or_default().push(model.clone());
    }
    map
}

/// Pure predicate enforcing the zero-idle-repaint rule for the pairing countdown timer (`V4-26`):
/// only ticks while the user is actively viewing the Peers page, has expanded "生成配对码",
/// and holds an unexpired code.
pub fn should_run_pairing_countdown(
    active_section: SettingsSection,
    generate_expanded: bool,
    issued_code: Option<&IssuedPairingCode>,
    now_ms: i64,
) -> bool {
    active_section == SettingsSection::Peers
        && generate_expanded
        && issued_code.is_some_and(|code| now_ms < code.payload.expires_at_ms)
}

/// Extended countdown predicate covering both legacy `wbpair1:` and permissioned `wbpair2:`
/// invites while preserving zero-idle-repaint outside the Peers section (`WO-119A-2`).
pub fn should_run_any_pairing_countdown(
    active_section: SettingsSection,
    generate_expanded: bool,
    issued_code: Option<&IssuedPairingCode>,
    permissioned_invite: Option<&GeneratedPermissionedInvite>,
    now_ms: i64,
) -> bool {
    should_run_pairing_countdown(active_section, generate_expanded, issued_code, now_ms)
        || (active_section == SettingsSection::Peers
            && permissioned_invite.is_some_and(|inv| now_ms < inv.expires_at_ms))
}

/// Lightweight initial/synced snapshot displayed by the secondary Settings window (`V4-24`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsSnapshot {
    pub theme_mode: ThemeMode,
    pub background_host_mode: bool,
    pub long_session_policy: LongSessionPolicyConfig,
    pub workspaces: Vec<WorkspaceProject>,
    pub active_workspace_id: Option<String>,
    pub project_default_harnesses: BTreeMap<String, HarnessKind>,
    pub local_host_identity: Option<HostIdentitySummary>,
    pub paired_peers: Vec<PairedPeerRecord>,
    pub peer_grants: Vec<PeerPermissionGrant>,
    pub generated_permissioned_invite: Option<GeneratedPermissionedInvite>,
    pub peer_statuses: BTreeMap<String, PeerHostStatusSnapshot>,
    pub peer_relay_url: Option<String>,
    pub peer_relay_connected: bool,
    pub peer_relay_status_message: Option<String>,
    pub peer_server_listen_addr: Option<String>,
    pub shared_workspaces: Vec<SharedWorkspaceRecord>,
    pub slash_templates: Vec<SlashPromptTemplate>,
    pub active_harness: HarnessKind,
    pub available_models: Vec<ModelOption>,
    pub models_by_harness: BTreeMap<HarnessKind, Vec<ModelOption>>,
    pub memory_readings: MemoryReadings,
    pub process_reclaim: BTreeMap<HarnessKind, ProcessReclaimReport>,
    pub archived_threads: Vec<ArchivedThreadRecord>,
    pub agy_quota: Option<AgyQuotaSnapshot>,
    pub codex_rate_limits: Option<CodexRateLimitsSnapshot>,
}

impl SettingsSnapshot {
    pub fn from_theme(theme_mode: ThemeMode) -> Self {
        let available_models = ModelOption::default_catalog();
        let models_by_harness = group_models_by_harness(&available_models);
        Self {
            theme_mode,
            background_host_mode: false,
            long_session_policy: LongSessionPolicyConfig::default(),
            workspaces: Vec::new(),
            active_workspace_id: None,
            project_default_harnesses: BTreeMap::new(),
            local_host_identity: None,
            paired_peers: Vec::new(),
            peer_grants: Vec::new(),
            generated_permissioned_invite: None,
            peer_statuses: BTreeMap::new(),
            peer_relay_url: None,
            peer_relay_connected: false,
            peer_relay_status_message: None,
            peer_server_listen_addr: None,
            shared_workspaces: Vec::new(),
            slash_templates: Vec::new(),
            active_harness: HarnessKind::Codex,
            available_models,
            models_by_harness,
            memory_readings: MemoryReadings::unmeasured(),
            process_reclaim: BTreeMap::new(),
            archived_threads: Vec::new(),
            agy_quota: None,
            codex_rate_limits: None,
        }
    }

    pub fn from_store(store: &WorkbenchStore, theme_mode: ThemeMode) -> Self {
        let mut process_reclaim = store.harness_reclaim_reports.clone();
        for harness in [HarnessKind::Codex, HarnessKind::Pi, HarnessKind::Agy] {
            process_reclaim
                .entry(harness)
                .or_insert_with(|| store.process_reclaim_for(harness));
        }
        let mut peer_statuses = BTreeMap::new();
        for peer in &store.paired_peers {
            let last_error = store
                .remote_host_states
                .get(&peer.host_id)
                .and_then(|st| st.last_error.clone());
            peer_statuses.insert(
                peer.host_id.clone(),
                PeerHostStatusSnapshot {
                    status: store.peer_connection_status(peer),
                    transport: Some(store.peer_transport_kind(peer)),
                    last_error,
                },
            );
        }
        let available_models = store.available_models.clone();
        let models_by_harness = group_models_by_harness(&available_models);
        Self {
            theme_mode,
            background_host_mode: store.background_host_mode,
            long_session_policy: store.long_session_policy.clone(),
            workspaces: store.workspaces.clone(),
            active_workspace_id: (!store.active_workspace_id.is_empty())
                .then(|| store.active_workspace_id.clone()),
            project_default_harnesses: BTreeMap::new(),
            local_host_identity: store.local_host_identity.clone(),
            paired_peers: store.paired_peers.clone(),
            peer_grants: Vec::new(),
            generated_permissioned_invite: None,
            peer_statuses,
            peer_relay_url: store.peer_relay_url.clone(),
            peer_relay_connected: store.peer_relay_connected,
            peer_relay_status_message: store.peer_relay_status_message.clone(),
            peer_server_listen_addr: store.peer_server_listen_addr.clone(),
            shared_workspaces: store.shared_workspaces.clone(),
            slash_templates: store.slash_templates.clone(),
            active_harness: store.active_harness(),
            available_models,
            models_by_harness,
            memory_readings: store.memory_readings.clone(),
            process_reclaim,
            archived_threads: store.archived_threads.clone(),
            agy_quota: store.agy_quota.clone(),
            codex_rate_limits: None,
        }
    }

    pub fn peer_grant_for(&self, peer_id: &str) -> Option<&PeerPermissionGrant> {
        self.peer_grants.iter().find(|g| g.peer_id == peer_id)
    }

    pub fn models_for_harness(&self, harness: HarnessKind) -> Vec<ModelOption> {
        self.models_by_harness
            .get(&harness)
            .cloned()
            .unwrap_or_default()
    }

    pub fn peer_status_for(&self, peer: &PairedPeerRecord) -> PeerConnectionStatus {
        if peer.revoked {
            return PeerConnectionStatus::Revoked;
        }
        self.peer_statuses
            .get(&peer.host_id)
            .map(|st| st.status)
            .unwrap_or(PeerConnectionStatus::Idle)
    }

    pub fn peer_last_error_for(&self, host_id: &str) -> Option<&str> {
        self.peer_statuses
            .get(host_id)
            .and_then(|st| st.last_error.as_deref())
    }

    /// Applies one targeted [`SettingsEvent`], returning an optional relay URL payload when
    /// `PeerRelayConfigUpdated` arrived (to be checked against `DraftFieldGuard`).
    pub fn apply_event(&mut self, event: SettingsEvent) -> SettingsEventApplyResult {
        let mut out = SettingsEventApplyResult::default();
        match event {
            SettingsEvent::SnapshotReplaced(mut snapshot) => {
                let relay = snapshot.peer_relay_url.clone();
                if snapshot.generated_permissioned_invite.is_none() {
                    snapshot.generated_permissioned_invite =
                        self.generated_permissioned_invite.clone();
                }
                if snapshot.peer_grants.is_empty() && !self.peer_grants.is_empty() {
                    snapshot.peer_grants = self.peer_grants.clone();
                }
                snapshot.models_by_harness = group_models_by_harness(&snapshot.available_models);
                *self = *snapshot;
                out.relay_url_update = Some(relay.unwrap_or_default());
                out.changed = true;
            }
            SettingsEvent::ThemeModeChanged(mode) => {
                if self.theme_mode != mode {
                    self.theme_mode = mode;
                    out.changed = true;
                }
            }
            SettingsEvent::BackgroundHostModeChanged { enabled } => {
                if self.background_host_mode != enabled {
                    self.background_host_mode = enabled;
                    out.changed = true;
                }
            }
            SettingsEvent::LongSessionPolicyUpdated(policy) => {
                let normalized = policy.normalized();
                if self.long_session_policy != normalized {
                    self.long_session_policy = normalized;
                    out.changed = true;
                }
            }
            SettingsEvent::WorkspacesUpdated {
                projects,
                active_workspace_id,
            } => {
                self.workspaces = projects;
                self.active_workspace_id = active_workspace_id;
                out.changed = true;
            }
            SettingsEvent::ProjectDefaultHarnessesUpdated(harnesses) => {
                if self.project_default_harnesses != harnesses {
                    self.project_default_harnesses = harnesses;
                    out.changed = true;
                }
            }
            SettingsEvent::LocalHostIdentityLoaded(identity) => {
                self.local_host_identity = Some(identity);
                out.changed = true;
            }
            SettingsEvent::PairingCodeGenerated(issued) => {
                out.issued_pairing_code = Some(issued);
                out.feedback = Some((
                    false,
                    "已生成一次性配对码（10 分钟有效，单次消费防重放）".to_string(),
                ));
                out.changed = true;
            }
            SettingsEvent::PermissionedPairingCodeGenerated(invite) => {
                self.generated_permissioned_invite = Some(invite.clone());
                out.generated_permissioned_invite = Some(invite);
                out.feedback = Some((
                    false,
                    "已生成分权限配对码（一次性防重放，仅暴露摘要不泄露本地路径）".to_string(),
                ));
                out.changed = true;
            }
            SettingsEvent::PeerInviteCancelled {
                invite_id,
                cancelled,
            } => {
                if self
                    .generated_permissioned_invite
                    .as_ref()
                    .is_some_and(|inv| inv.invite_id == invite_id)
                {
                    self.generated_permissioned_invite = None;
                }
                out.cancelled_invite_id = Some(invite_id);
                out.feedback = Some((
                    false,
                    if cancelled {
                        "已取消该分权限配对码".to_string()
                    } else {
                        "该分权限配对码已失效或已被使用".to_string()
                    },
                ));
                out.changed = true;
            }
            SettingsEvent::PeerGrantsLoaded(grants) => {
                self.peer_grants = grants;
                out.peer_grants_loaded = true;
                out.changed = true;
            }
            SettingsEvent::PeerGrantUpdated(grant) => {
                if let Some(existing) = self
                    .peer_grants
                    .iter_mut()
                    .find(|g| g.peer_id == grant.peer_id)
                {
                    *existing = grant.clone();
                } else {
                    self.peer_grants.push(grant.clone());
                }
                let peer_id = grant.peer_id.clone();
                let version = grant.version;
                out.updated_peer_grant = Some(grant);
                out.feedback = Some((false, format!("已保存节点 {peer_id} 的授权权限（v{version}）")));
                out.changed = true;
            }
            SettingsEvent::PeerGrantRevoked { peer_id } => {
                if let Some(existing) = self.peer_grants.iter_mut().find(|g| g.peer_id == peer_id) {
                    existing.revoked_at_ms = Some(workbench_core::store::unix_epoch_ms());
                }
                out.revoked_peer_grant_id = Some(peer_id.clone());
                out.feedback = Some((
                    false,
                    format!("已撤销节点 {peer_id} 的入站授权（已保留 mTLS 配对信任）"),
                ));
                out.changed = true;
            }
            SettingsEvent::PeerPaired {
                peer_host_id,
                peers,
            } => {
                self.peer_statuses
                    .retain(|id, _| peers.iter().any(|p| p.host_id == *id));
                self.paired_peers = peers;
                out.lock_feedback_keys.push(peer_host_id);
                out.changed = true;
            }
            SettingsEvent::PairedPeersUpdated(peers) => {
                self.peer_statuses
                    .retain(|id, _| peers.iter().any(|p| p.host_id == *id));
                self.paired_peers = peers;
                out.changed = true;
            }
            SettingsEvent::PeerHostStatusUpdated {
                host_id,
                status,
                last_error,
            } => {
                let was_online = self
                    .peer_statuses
                    .get(&host_id)
                    .is_some_and(|st| st.status == PeerConnectionStatus::Online);
                let entry = self.peer_statuses.entry(host_id.clone()).or_default();
                entry.status = status;
                entry.last_error = last_error;
                if status == PeerConnectionStatus::Online && !was_online {
                    out.lock_feedback_keys.push(host_id);
                }
                out.changed = true;
            }
            SettingsEvent::PeerTransportUpdated { host_id, transport } => {
                let entry = self.peer_statuses.entry(host_id).or_default();
                entry.transport = Some(transport);
                out.changed = true;
            }
            SettingsEvent::PeerServerStarted { listen_addr } => {
                self.peer_server_listen_addr = Some(listen_addr);
                out.changed = true;
            }
            SettingsEvent::PeerRelayConfigUpdated { relay_url } => {
                self.peer_relay_url = relay_url.clone();
                let next_text = relay_url.clone().unwrap_or_default();
                out.relay_url_update = Some(next_text);
                out.feedback = Some((
                    false,
                    match relay_url {
                        Some(url) => format!("已保存 Relay 地址：{url}"),
                        None => "已关闭云端 Relay 穿透配置".to_string(),
                    },
                ));
                out.changed = true;
            }
            SettingsEvent::PeerRelayStatusUpdated {
                relay_url,
                connected,
                message,
            } => {
                let was_connected = self.peer_relay_connected;
                self.peer_relay_url = relay_url;
                self.peer_relay_connected = connected;
                self.peer_relay_status_message = Some(message);
                if connected && !was_connected {
                    out.lock_feedback_keys
                        .push(crate::theme::motion::PeerLockFeedbackState::RELAY_KEY.to_string());
                }
                out.changed = true;
            }
            SettingsEvent::SharedWorkspacesUpdated(workspaces) => {
                self.shared_workspaces = workspaces;
                out.changed = true;
            }
            SettingsEvent::SharedWorkspaceToggled {
                workspace,
                workspaces,
            } => {
                self.shared_workspaces = workspaces;
                out.feedback = Some((
                    false,
                    if workspace.enabled {
                        format!("已开放共享工作区白名单 ID：{}", workspace.shared_workspace_id)
                    } else {
                        format!("已停用共享工作区白名单 ID：{}", workspace.shared_workspace_id)
                    },
                ));
                out.changed = true;
            }
            SettingsEvent::SlashTemplatesUpdated(templates) => {
                self.slash_templates = templates;
                out.changed = true;
            }
            SettingsEvent::ModelsLoaded { harness, models } => {
                if !models.is_empty() {
                    let others: Vec<ModelOption> = self
                        .available_models
                        .iter()
                        .filter(|m| m.harness != harness)
                        .cloned()
                        .collect();
                    let mut merged = models;
                    merged.extend(others);
                    if self.available_models != merged {
                        self.available_models = merged;
                        self.models_by_harness = group_models_by_harness(&self.available_models);
                        out.changed = true;
                    }
                }
            }
            SettingsEvent::MemoryTelemetryUpdated(readings) => {
                if self.memory_readings != readings {
                    self.memory_readings = readings;
                    out.changed = true;
                }
            }
            SettingsEvent::ProcessReclaimUpdated(report) => {
                self.process_reclaim.insert(report.harness, report);
                out.changed = true;
            }
            SettingsEvent::ArchivedThreadsUpdated(archived) => {
                if self.archived_threads != archived {
                    self.archived_threads = archived;
                    out.changed = true;
                }
            }
            SettingsEvent::AgyQuotaUpdated(quota) => {
                if self.agy_quota != quota {
                    self.agy_quota = quota;
                    out.changed = true;
                }
            }
            SettingsEvent::CodexRateLimitsUpdated(snapshot) => {
                if self.codex_rate_limits != snapshot {
                    self.codex_rate_limits = snapshot;
                    out.changed = true;
                }
            }
            SettingsEvent::OperationError { operation, message } => {
                out.failed_relay_submit = operation == "SetPeerRelayUrl";
                if operation == "UpdatePeerGrant" {
                    let is_conflict = message.contains("version_conflict");
                    out.peer_grant_version_conflict = is_conflict;
                    let friendly = if is_conflict {
                        format!("权限版本冲突（该节点授权已被更新），已自动刷新最新授权：{message}")
                    } else {
                        format!("保存节点权限失败：{message}")
                    };
                    out.failed_update_peer_grant_error = Some(friendly.clone());
                    out.feedback = Some((true, friendly));
                } else {
                    out.feedback = Some((true, format!("{operation}: {message}")));
                }
                out.changed = true;
            }
        }
        out
    }
}

#[derive(Debug, Default)]
pub struct SettingsEventApplyResult {
    pub changed: bool,
    pub relay_url_update: Option<String>,
    pub issued_pairing_code: Option<IssuedPairingCode>,
    pub generated_permissioned_invite: Option<GeneratedPermissionedInvite>,
    pub cancelled_invite_id: Option<String>,
    pub peer_grants_loaded: bool,
    pub updated_peer_grant: Option<PeerPermissionGrant>,
    pub revoked_peer_grant_id: Option<String>,
    pub peer_grant_version_conflict: bool,
    pub failed_update_peer_grant_error: Option<String>,
    pub failed_relay_submit: bool,
    pub feedback: Option<(bool, String)>,
    pub lock_feedback_keys: Vec<String>,
}

/// Targeted lightweight events forwarded from the main window's sole `CoreEvent` subscriber
/// to [`crate::settings::SettingsWindow`]. High-frequency streaming events (`StreamTextDelta`,
/// transcript updates, tool output deltas) are strictly excluded (`V4-24`).
#[derive(Debug, Clone, PartialEq)]
pub enum SettingsEvent {
    SnapshotReplaced(Box<SettingsSnapshot>),
    ThemeModeChanged(ThemeMode),
    BackgroundHostModeChanged {
        enabled: bool,
    },
    LongSessionPolicyUpdated(LongSessionPolicyConfig),
    WorkspacesUpdated {
        projects: Vec<WorkspaceProject>,
        active_workspace_id: Option<String>,
    },
    ProjectDefaultHarnessesUpdated(BTreeMap<String, HarnessKind>),
    LocalHostIdentityLoaded(HostIdentitySummary),
    PairingCodeGenerated(IssuedPairingCode),
    PermissionedPairingCodeGenerated(GeneratedPermissionedInvite),
    PeerInviteCancelled {
        invite_id: String,
        cancelled: bool,
    },
    PeerGrantsLoaded(Vec<PeerPermissionGrant>),
    PeerGrantUpdated(PeerPermissionGrant),
    PeerGrantRevoked {
        peer_id: String,
    },
    PeerPaired {
        peer_host_id: String,
        peers: Vec<PairedPeerRecord>,
    },
    PairedPeersUpdated(Vec<PairedPeerRecord>),
    PeerHostStatusUpdated {
        host_id: String,
        status: PeerConnectionStatus,
        last_error: Option<String>,
    },
    PeerTransportUpdated {
        host_id: String,
        transport: PeerTransportKind,
    },
    PeerServerStarted {
        listen_addr: String,
    },
    PeerRelayConfigUpdated {
        relay_url: Option<String>,
    },
    PeerRelayStatusUpdated {
        relay_url: Option<String>,
        connected: bool,
        message: String,
    },
    SharedWorkspacesUpdated(Vec<SharedWorkspaceRecord>),
    SharedWorkspaceToggled {
        workspace: SharedWorkspaceRecord,
        workspaces: Vec<SharedWorkspaceRecord>,
    },
    SlashTemplatesUpdated(Vec<SlashPromptTemplate>),
    ModelsLoaded {
        harness: HarnessKind,
        models: Vec<ModelOption>,
    },
    MemoryTelemetryUpdated(MemoryReadings),
    ProcessReclaimUpdated(ProcessReclaimReport),
    ArchivedThreadsUpdated(Vec<ArchivedThreadRecord>),
    AgyQuotaUpdated(Option<AgyQuotaSnapshot>),
    CodexRateLimitsUpdated(Option<CodexRateLimitsSnapshot>),
    OperationError {
        operation: String,
        message: String,
    },
}

/// Returns `true` ONLY for Core events relevant to Settings pages.
///
/// Explicitly rejects `StreamTextDelta`, `ReasoningDelta`, `ToolOutputDelta`, `BtwExplainDelta`,
/// `BtwExplainFinished`, transcript updates, search results, and turn-level streaming traffic
/// (`V4-24`, P0 Red Line 7, `WO-120B`).
pub fn should_forward_core_event(event: &CoreEvent) -> bool {
    match event {
        CoreEvent::InitialStateLoaded(_)
        | CoreEvent::WorkspaceOpened { .. }
        | CoreEvent::WorkspaceRemoved { .. }
        | CoreEvent::ProjectWorktreePolicyUpdated { .. }
        | CoreEvent::MemoryTelemetryUpdated(_)
        | CoreEvent::ProcessReclaimUpdated(_)
        | CoreEvent::SlashTemplatesUpdated { .. }
        | CoreEvent::ModelsLoaded { .. }
        | CoreEvent::BackgroundHostModeChanged { .. }
        | CoreEvent::LongSessionPolicyUpdated(_)
        | CoreEvent::LocalHostIdentityLoaded(_)
        | CoreEvent::PairingCodeGenerated(_)
        | CoreEvent::PermissionedPairingCodeGenerated { .. }
        | CoreEvent::PeerInviteCancelled { .. }
        | CoreEvent::PeerGrantsLoaded { .. }
        | CoreEvent::PeerGrantUpdated { .. }
        | CoreEvent::PeerGrantRevoked { .. }
        | CoreEvent::PeerPaired { .. }
        | CoreEvent::PairedPeersLoaded(_)
        | CoreEvent::PairedPeerRevocationUpdated { .. }
        | CoreEvent::PairedPeerRemoved { .. }
        | CoreEvent::PeerTransportUpdated { .. }
        | CoreEvent::RemoteHostThreadsLoaded(_)
        | CoreEvent::SharedWorkspaceUpdated { .. }
        | CoreEvent::SharedWorkspacesLoaded(_)
        | CoreEvent::PeerServerStarted { .. }
        | CoreEvent::PeerRelayConfigUpdated { .. }
        | CoreEvent::PeerRelayStatusUpdated { .. }
        | CoreEvent::ThreadArchived { .. }
        | CoreEvent::ThreadUnarchived { .. }
        | CoreEvent::ArchivedThreadsLoaded(_)
        | CoreEvent::ArchivedThreadsPurged { .. }
        | CoreEvent::AgyQuotaUpdated { .. }
        | CoreEvent::CodexRateLimitsUpdated(_) => true,
        CoreEvent::Error { operation, .. } => {
            matches!(
                operation.as_str(),
                "OpenWorkspace"
                    | "OpenUncategorizedWorkspace"
                    | "RemoveWorkspaceMigrateToUncategorized"
                    | "SetProjectWorktreePolicy"
                    | "SetBackgroundHostMode"
                    | "UpdateLongSessionPolicy"
                    | "GeneratePairingCode"
                    | "GeneratePermissionedPairingCode"
                    | "CancelPeerInvite"
                    | "UpdatePeerGrant"
                    | "RevokePeerGrant"
                    | "ListPeerGrants"
                    | "ConsumePairingCode"
                    | "SetPairedPeerRevoked"
                    | "RemovePairedPeer"
                    | "SetSharedWorkspaceEnabled"
                    | "SetPeerRelayUrl"
                    | "UpsertSlashTemplate"
                    | "DeleteSlashTemplate"
                    | "SetHarnessDefaults"
                    | "SyncAllHarnessDefaults"
                    | "ReclaimIdleProcess"
                    | "RenameThread"
                    | "ArchiveThread"
                    | "UnarchiveThread"
                    | "ListArchivedThreads"
                    | "PurgeAllArchivedThreads"
            ) || extract_remote_error_host_id(operation).is_some()
        }
        _ => false,
    }
}

/// Maps an accepted `CoreEvent` to a targeted [`SettingsEvent`]; returns `None` for all
/// high-frequency streaming and transcript events (including `CoreEvent::StreamTextDelta`).
pub fn filter_core_event_for_settings(
    event: &CoreEvent,
    store: &WorkbenchStore,
    theme_mode: ThemeMode,
) -> Option<SettingsEvent> {
    if !should_forward_core_event(event) {
        return None;
    }
    match event {
        CoreEvent::InitialStateLoaded(_) => Some(SettingsEvent::SnapshotReplaced(Box::new(
            SettingsSnapshot::from_store(store, theme_mode),
        ))),
        CoreEvent::WorkspaceOpened { projects, .. }
        | CoreEvent::WorkspaceRemoved { projects, .. }
        | CoreEvent::ProjectWorktreePolicyUpdated { projects, .. } => {
            Some(SettingsEvent::WorkspacesUpdated {
                projects: projects.clone(),
                active_workspace_id: (!store.active_workspace_id.is_empty())
                    .then(|| store.active_workspace_id.clone()),
            })
        }
        CoreEvent::MemoryTelemetryUpdated(_) => Some(SettingsEvent::MemoryTelemetryUpdated(
            store.memory_readings.clone(),
        )),
        CoreEvent::ProcessReclaimUpdated(report) => {
            Some(SettingsEvent::ProcessReclaimUpdated(report.clone()))
        }
        CoreEvent::SlashTemplatesUpdated { templates } => {
            Some(SettingsEvent::SlashTemplatesUpdated(templates.clone()))
        }
        CoreEvent::ModelsLoaded { harness, models } => Some(SettingsEvent::ModelsLoaded {
            harness: *harness,
            models: models.clone(),
        }),
        CoreEvent::BackgroundHostModeChanged { enabled } => {
            Some(SettingsEvent::BackgroundHostModeChanged { enabled: *enabled })
        }
        CoreEvent::LongSessionPolicyUpdated(policy) => {
            Some(SettingsEvent::LongSessionPolicyUpdated(policy.clone()))
        }
        CoreEvent::LocalHostIdentityLoaded(identity) => {
            Some(SettingsEvent::LocalHostIdentityLoaded(identity.clone()))
        }
        CoreEvent::PairingCodeGenerated(issued) => {
            Some(SettingsEvent::PairingCodeGenerated(issued.clone()))
        }
        CoreEvent::PermissionedPairingCodeGenerated {
            invite_id,
            code,
            expires_at_ms,
            grant_digest,
        } => Some(SettingsEvent::PermissionedPairingCodeGenerated(
            GeneratedPermissionedInvite {
                invite_id: invite_id.clone(),
                code: code.clone(),
                expires_at_ms: *expires_at_ms,
                grant_digest: grant_digest.clone(),
                summary_text: format_permissioned_invite_summary_from_code(code),
            },
        )),
        CoreEvent::PeerInviteCancelled {
            invite_id,
            cancelled,
        } => Some(SettingsEvent::PeerInviteCancelled {
            invite_id: invite_id.clone(),
            cancelled: *cancelled,
        }),
        CoreEvent::PeerGrantsLoaded { grants } => {
            Some(SettingsEvent::PeerGrantsLoaded(grants.clone()))
        }
        CoreEvent::PeerGrantUpdated { grant } => {
            Some(SettingsEvent::PeerGrantUpdated(grant.clone()))
        }
        CoreEvent::PeerGrantRevoked { peer_id } => Some(SettingsEvent::PeerGrantRevoked {
            peer_id: peer_id.clone(),
        }),
        CoreEvent::PeerPaired { peer, peers } => Some(SettingsEvent::PeerPaired {
            peer_host_id: peer.host_id.clone(),
            peers: peers.clone(),
        }),
        CoreEvent::PairedPeersLoaded(peers)
        | CoreEvent::PairedPeerRevocationUpdated { peers, .. }
        | CoreEvent::PairedPeerRemoved { peers, .. } => {
            Some(SettingsEvent::PairedPeersUpdated(peers.clone()))
        }
        CoreEvent::PeerTransportUpdated { host_id, transport } => {
            Some(SettingsEvent::PeerTransportUpdated {
                host_id: host_id.clone(),
                transport: *transport,
            })
        }
        CoreEvent::RemoteHostThreadsLoaded(page) => Some(SettingsEvent::PeerHostStatusUpdated {
            host_id: page.host_id.clone(),
            status: PeerConnectionStatus::Online,
            last_error: None,
        }),
        CoreEvent::SharedWorkspaceUpdated {
            workspace,
            workspaces,
        } => Some(SettingsEvent::SharedWorkspaceToggled {
            workspace: workspace.clone(),
            workspaces: workspaces.clone(),
        }),
        CoreEvent::SharedWorkspacesLoaded(workspaces) => {
            Some(SettingsEvent::SharedWorkspacesUpdated(workspaces.clone()))
        }
        CoreEvent::PeerServerStarted { listen_addr, .. } => {
            Some(SettingsEvent::PeerServerStarted {
                listen_addr: listen_addr.clone(),
            })
        }
        CoreEvent::PeerRelayConfigUpdated { relay_url } => {
            Some(SettingsEvent::PeerRelayConfigUpdated {
                relay_url: relay_url.clone(),
            })
        }
        CoreEvent::PeerRelayStatusUpdated {
            relay_url,
            connected,
            message,
        } => Some(SettingsEvent::PeerRelayStatusUpdated {
            relay_url: relay_url.clone(),
            connected: *connected,
            message: message.clone(),
        }),
        CoreEvent::ThreadArchived {
            archived_threads, ..
        }
        | CoreEvent::ThreadUnarchived {
            archived_threads, ..
        }
        | CoreEvent::ArchivedThreadsLoaded(archived_threads)
        | CoreEvent::ArchivedThreadsPurged {
            archived_threads, ..
        } => Some(SettingsEvent::ArchivedThreadsUpdated(
            archived_threads.clone(),
        )),
        CoreEvent::AgyQuotaUpdated { quota, .. } => {
            Some(SettingsEvent::AgyQuotaUpdated(quota.clone()))
        }
        CoreEvent::CodexRateLimitsUpdated(snapshot) => {
            Some(SettingsEvent::CodexRateLimitsUpdated(snapshot.clone()))
        }
        CoreEvent::Error { operation, message } => {
            if let Some(host_id) = extract_remote_error_host_id(operation) {
                Some(SettingsEvent::PeerHostStatusUpdated {
                    host_id,
                    status: PeerConnectionStatus::Offline,
                    last_error: Some(message.clone()),
                })
            } else {
                Some(SettingsEvent::OperationError {
                    operation: operation.clone(),
                    message: message.clone(),
                })
            }
        }
        _ => None,
    }
}

/// Action returned by [`SettingsOpenCoordinator::request_open`] to coalesce rapid clicks into
/// at most one secondary Settings window (`V4-22`, P0 Red Line 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsOpenAction {
    FocusAndSwitch(SettingsSection),
    CoalescedInFlight(SettingsSection),
    SpawnWindow(SettingsSection),
}

/// Evaluates one `open_or_focus_settings` request against `AppHostState`'s window/opening flags,
/// updating `opening` and `last_section` atomically so 20 rapid calls spawn at most 1 window.
pub fn plan_settings_open(
    has_window: bool,
    opening: &mut bool,
    last_section: &mut SettingsSection,
    requested: Option<SettingsSection>,
) -> SettingsOpenAction {
    let target = requested.unwrap_or(*last_section);
    *last_section = target;
    if has_window {
        SettingsOpenAction::FocusAndSwitch(target)
    } else if *opening {
        SettingsOpenAction::CoalescedInFlight(target)
    } else {
        *opening = true;
        SettingsOpenAction::SpawnWindow(target)
    }
}

/// Deterministic state machine ensuring rapid repeated `open_or_focus_settings` calls create
/// exactly 1 Settings window and land on the last requested section.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SettingsOpenCoordinator {
    pub has_window: bool,
    pub opening: bool,
    pub target_section: SettingsSection,
}

#[cfg(test)]
impl SettingsOpenCoordinator {
    pub fn request_open(&mut self, section: Option<SettingsSection>) -> SettingsOpenAction {
        plan_settings_open(
            self.has_window,
            &mut self.opening,
            &mut self.target_section,
            section,
        )
    }

    pub fn finish_open(&mut self, succeeded: bool, main_window_alive: bool) -> Option<SettingsSection> {
        self.opening = false;
        if succeeded && main_window_alive {
            self.has_window = true;
            Some(self.target_section)
        } else {
            self.has_window = false;
            None
        }
    }

    pub fn on_closed(&mut self) {
        self.has_window = false;
        self.opening = false;
    }
}

/// Pure routing decision for `on_window_closed` across the main and settings windows (`V4-23`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DualWindowCloseTarget {
    MainWindow,
    SettingsWindow,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DualWindowClosePlan {
    pub target: DualWindowCloseTarget,
    pub flush_main_draft: bool,
    pub close_settings_window: bool,
    pub update_tray_hidden: bool,
    pub quit_app: bool,
    pub auto_reopen_settings_on_restore: bool,
}

/// Evaluates the dual-window close state machine strictly by `WindowId` (`V4-23`, P0 Red Line 6).
pub const fn plan_dual_window_close(
    main_window_id: Option<u64>,
    settings_window_id: Option<u64>,
    closed_id: u64,
    background_host_mode: bool,
    explicit_exit_requested: bool,
) -> DualWindowClosePlan {
    if let Some(sid) = settings_window_id
        && sid == closed_id
    {
        return DualWindowClosePlan {
            target: DualWindowCloseTarget::SettingsWindow,
            flush_main_draft: false,
            close_settings_window: false,
            update_tray_hidden: false,
            quit_app: false,
            auto_reopen_settings_on_restore: false,
        };
    }

    if let Some(mid) = main_window_id
        && mid == closed_id
    {
        let should_quit = explicit_exit_requested || !background_host_mode;
        return DualWindowClosePlan {
            target: DualWindowCloseTarget::MainWindow,
            flush_main_draft: true,
            close_settings_window: settings_window_id.is_some(),
            update_tray_hidden: background_host_mode && !explicit_exit_requested,
            quit_app: should_quit,
            auto_reopen_settings_on_restore: false,
        };
    }

    DualWindowClosePlan {
        target: DualWindowCloseTarget::Unknown,
        flush_main_draft: false,
        close_settings_window: false,
        update_tray_hidden: false,
        quit_app: false,
        auto_reopen_settings_on_restore: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_core::lifecycle::ReclaimPhase;
    use workbench_core::model::SequencedTranscriptItem;
    use workbench_core::model::TranscriptItem;
    use workbench_core::process::ProcessTreeTelemetry;

    #[test]
    fn settings_section_routing_groups_labels_and_titles() {
        assert_eq!(SettingsSection::ALL.len(), 8);
        assert_eq!(SettingsGroup::ALL.len(), 3);

        assert_eq!(
            SettingsGroup::Preferences.sections(),
            &[
                SettingsSection::Appearance,
                SettingsSection::Engines,
                SettingsSection::Background,
            ]
        );
        assert_eq!(
            SettingsGroup::Management.sections(),
            &[
                SettingsSection::Workspaces,
                SettingsSection::Archived,
                SettingsSection::Peers,
            ]
        );
        assert_eq!(
            SettingsGroup::Diagnostics.sections(),
            &[SettingsSection::Usage, SettingsSection::Monitor]
        );

        assert_eq!(SettingsSection::Appearance.window_title(), "外观与动效 — 薛定谔的魔盒");
        assert_eq!(SettingsSection::Engines.window_title(), "引擎与模板 — 薛定谔的魔盒");
        assert_eq!(SettingsSection::Background.window_title(), "后台与托盘 — 薛定谔的魔盒");
        assert_eq!(SettingsSection::Workspaces.window_title(), "工作区 — 薛定谔的魔盒");
        assert_eq!(SettingsSection::Archived.window_title(), "已归档 — 薛定谔的魔盒");
        assert_eq!(SettingsSection::Peers.window_title(), "多主机与中继 — 薛定谔的魔盒");
        assert_eq!(SettingsSection::Usage.window_title(), "用量统计 — 薛定谔的魔盒");
        assert_eq!(SettingsSection::Monitor.window_title(), "运行监控 — 薛定谔的魔盒");

        for section in SettingsSection::ALL {
            assert_eq!(SettingsSection::from_key(section.key()), Some(section));
            assert!(!section.subtitle().is_empty());
        }
        assert_eq!(SettingsSection::from_key("unknown"), None);
    }

    #[test]
    fn open_coordinator_coalesces_20_rapid_clicks_into_one_window_at_last_section() {
        let mut coord = SettingsOpenCoordinator::default();
        let sections = SettingsSection::ALL;
        let mut spawn_count = 0usize;

        for i in 0..20 {
            let req = sections[i % sections.len()];
            match coord.request_open(Some(req)) {
                SettingsOpenAction::SpawnWindow(_) => spawn_count += 1,
                SettingsOpenAction::CoalescedInFlight(_) => {}
                SettingsOpenAction::FocusAndSwitch(_) => {
                    panic!("cannot focus before initial async open completes")
                }
            }
        }

        assert_eq!(spawn_count, 1, "20 rapid calls must only spawn 1 settings window");
        let last_requested = sections[19 % sections.len()];
        assert_eq!(coord.target_section, last_requested);
        assert_eq!(
            coord.finish_open(true, true),
            Some(last_requested),
            "completed window must switch to the last requested section"
        );
        assert!(coord.has_window);
        assert!(!coord.opening);

        // Subsequent calls focus & switch the single existing window instead of spawning another.
        assert_eq!(
            coord.request_open(Some(SettingsSection::Monitor)),
            SettingsOpenAction::FocusAndSwitch(SettingsSection::Monitor)
        );
        assert_eq!(
            coord.request_open(None),
            SettingsOpenAction::FocusAndSwitch(SettingsSection::Monitor)
        );

        // If main window closed while open was in flight, finish_open rejects orphan creation.
        coord.on_closed();
        assert_eq!(
            coord.request_open(Some(SettingsSection::Peers)),
            SettingsOpenAction::SpawnWindow(SettingsSection::Peers)
        );
        assert_eq!(coord.finish_open(true, false), None);
        assert!(!coord.has_window);
    }

    #[test]
    fn settings_event_filter_strictly_blocks_stream_deltas_and_forwards_settings_events() {
        let store = WorkbenchStore::with_demo_data();

        // High-frequency streaming / transcript events MUST be dropped.
        let blocked = [
            CoreEvent::StreamTextDelta {
                thread_id: "thr-1".into(),
                item_id: "item-1".into(),
                delta: "hello".into(),
            },
            CoreEvent::ReasoningDelta {
                thread_id: "thr-1".into(),
                item_id: "item-2".into(),
                delta: "thinking".into(),
                is_summary: true,
            },
            CoreEvent::ToolOutputDelta {
                thread_id: "thr-1".into(),
                item_id: "item-3".into(),
                delta: "stdout".into(),
            },
            CoreEvent::BtwExplainDelta {
                request_id: "btw-req-1".into(),
                thread_id: "thr-1".into(),
                delta: "side explain chunk".into(),
            },
            CoreEvent::BtwExplainFinished {
                request_id: "btw-req-1".into(),
                thread_id: "thr-1".into(),
                ok: true,
                error: None,
            },
            CoreEvent::TranscriptItemAppended {
                thread_id: "thr-1".into(),
                item: SequencedTranscriptItem {
                    item_seq: 1,
                    item: TranscriptItem::user("u1", "hi", "刚刚"),
                },
            },
            CoreEvent::DraftSaved {
                draft_key: "thr-1".into(),
                version: 1,
                saved_len: 2,
                applied: true,
            },
        ];
        for ev in &blocked {
            assert!(
                !should_forward_core_event(ev),
                "should_forward_core_event must reject {ev:?}"
            );
            assert_eq!(
                filter_core_event_for_settings(ev, &store, ThemeMode::Dark),
                None,
                "filter_core_event_for_settings must return None for {ev:?}"
            );
        }

        // Targeted settings/monitor/peer events MUST be forwarded.
        let bg_ev = CoreEvent::BackgroundHostModeChanged { enabled: true };
        assert_eq!(
            filter_core_event_for_settings(&bg_ev, &store, ThemeMode::Dark),
            Some(SettingsEvent::BackgroundHostModeChanged { enabled: true })
        );

        let relay_ev = CoreEvent::PeerRelayConfigUpdated {
            relay_url: Some("wss://relay.example.com".into()),
        };
        assert_eq!(
            filter_core_event_for_settings(&relay_ev, &store, ThemeMode::Dark),
            Some(SettingsEvent::PeerRelayConfigUpdated {
                relay_url: Some("wss://relay.example.com".into())
            })
        );

        let mem_ev = CoreEvent::MemoryTelemetryUpdated(ProcessTreeTelemetry {
            app_pid: 1234,
            app_private_ws_bytes: 64 * 1024 * 1024,
            codex_pid: None,
            codex_private_ws_bytes: 0,
            other_children_private_ws_bytes: 0,
            total_private_ws_bytes: 64 * 1024 * 1024,
            peak_total_private_ws_bytes: 64 * 1024 * 1024,
            alive_child_processes: 0,
            alive_child_pids: Vec::new(),
            skipped_pids: 0,
        });
        assert!(matches!(
            filter_core_event_for_settings(&mem_ev, &store, ThemeMode::Dark),
            Some(SettingsEvent::MemoryTelemetryUpdated(_))
        ));

        let reclaim_ev = CoreEvent::ProcessReclaimUpdated(ProcessReclaimReport {
            harness: HarnessKind::Codex,
            thread_id: None,
            phase: ReclaimPhase::Idle,
            process_running: false,
            alive_child_processes: 0,
            blockers: Vec::new(),
            message: "idle".into(),
            last_resume_latency_ms: None,
            last_resumed_session_id: None,
            queued_prompts: 0,
            auto_triggered: false,
        });
        assert!(matches!(
            filter_core_event_for_settings(&reclaim_ev, &store, ThemeMode::Dark),
            Some(SettingsEvent::ProcessReclaimUpdated(_))
        ));
    }

    #[test]
    fn draft_field_guard_prevents_async_receipts_from_overwriting_active_edits() {
        let mut guard = DraftFieldGuard::new("wss://old.example.com".to_string());
        assert!(!guard.is_dirty());

        // 1. User starts typing and submits v1 (`wss://v1.example.com`).
        guard.on_user_edit("wss://v1.example.com".to_string());
        assert!(guard.is_dirty());
        let submitted_v1 = guard.begin_submit();
        assert_eq!(submitted_v1, "wss://v1.example.com");
        assert!(guard.has_pending_submit());

        // 2. While v1 save is in-flight, user keeps typing v2 (`wss://v2-typing.example.com`).
        guard.on_user_edit("wss://v2-typing.example.com".to_string());

        // 3. Stale async receipt for v1 arrives -> MUST NOT overwrite v2-typing!
        let outcome = guard.on_async_confirmed(&submitted_v1);
        assert_eq!(outcome, DraftSyncOutcome::PreservedLocalEdits);
        assert_eq!(guard.confirmed(), "wss://v1.example.com");
        assert_eq!(guard.draft(), "wss://v2-typing.example.com");
        assert!(guard.is_dirty());
        assert!(!guard.has_pending_submit());

        // 4. Unrelated external update while user still has dirty local edits -> ignored for input!
        assert_eq!(
            guard.on_external_update("wss://remote.example.com".to_string()),
            None
        );
        assert_eq!(guard.draft(), "wss://v2-typing.example.com");

        // 5. User submits v2 and receipt matches current draft -> dirty clears cleanly.
        let submitted_v2 = guard.begin_submit();
        assert_eq!(
            guard.on_async_confirmed(&submitted_v2),
            DraftSyncOutcome::ConfirmedMatchesDraft
        );
        assert!(!guard.is_dirty());
        assert_eq!(guard.confirmed(), "wss://v2-typing.example.com");

        // 6. Now idle -> external update propagates cleanly to input.
        assert_eq!(
            guard.on_external_update("wss://synced.example.com".to_string()),
            Some(&"wss://synced.example.com".to_string())
        );
        assert_eq!(guard.draft(), "wss://synced.example.com");
        assert!(!guard.is_dirty());

        // 7. End-to-end with SettingsSnapshot::apply_event(PeerRelayConfigUpdated) while dirty.
        let mut snap = SettingsSnapshot::from_theme(ThemeMode::Dark);
        guard.on_user_edit("wss://editing-in-progress.example.com".to_string());
        let res = snap.apply_event(SettingsEvent::PeerRelayConfigUpdated {
            relay_url: Some("wss://stale-server.example.com".to_string()),
        });
        assert_eq!(
            res.relay_url_update.as_deref(),
            Some("wss://stale-server.example.com")
        );
        assert_eq!(
            guard.on_external_update(res.relay_url_update.unwrap()),
            None,
            "snapshot relay event must not overwrite active user typing"
        );
        assert_eq!(guard.draft(), "wss://editing-in-progress.example.com");
    }

    #[test]
    fn dual_window_close_state_machine_enforces_p0_redline_6() {
        let main_id = Some(100u64);
        let settings_id = Some(200u64);

        // 1. Closing settings window never quits, never alters tray, never flushes main draft.
        for bg in [false, true] {
            let plan = plan_dual_window_close(main_id, settings_id, 200, bg, false);
            assert_eq!(plan.target, DualWindowCloseTarget::SettingsWindow);
            assert!(!plan.flush_main_draft);
            assert!(!plan.close_settings_window);
            assert!(!plan.update_tray_hidden);
            assert!(!plan.quit_app);
        }

        // 2. Closing main window in DesktopCoupled mode: flush draft + close settings + quit.
        let desktop_plan = plan_dual_window_close(main_id, settings_id, 100, false, false);
        assert_eq!(desktop_plan.target, DualWindowCloseTarget::MainWindow);
        assert!(desktop_plan.flush_main_draft);
        assert!(desktop_plan.close_settings_window);
        assert!(!desktop_plan.update_tray_hidden);
        assert!(desktop_plan.quit_app);

        // 3. Closing main window in BackgroundHost mode: flush draft + close settings (no orphan!) + hide to tray, do not quit, do not reopen settings on restore.
        let bg_plan = plan_dual_window_close(main_id, settings_id, 100, true, false);
        assert_eq!(bg_plan.target, DualWindowCloseTarget::MainWindow);
        assert!(bg_plan.flush_main_draft);
        assert!(bg_plan.close_settings_window);
        assert!(bg_plan.update_tray_hidden);
        assert!(!bg_plan.quit_app);
        assert!(!bg_plan.auto_reopen_settings_on_restore);

        // 4. Explicit exit in BackgroundHost mode quits and closes both windows.
        let explicit_plan = plan_dual_window_close(main_id, settings_id, 100, true, true);
        assert!(explicit_plan.flush_main_draft);
        assert!(explicit_plan.close_settings_window);
        assert!(!explicit_plan.update_tray_hidden);
        assert!(explicit_plan.quit_app);

        // 5. Unknown closed window id is a pure no-op.
        let unknown_plan = plan_dual_window_close(main_id, settings_id, 999, true, false);
        assert_eq!(unknown_plan.target, DualWindowCloseTarget::Unknown);
        assert!(!unknown_plan.flush_main_draft);
        assert!(!unknown_plan.close_settings_window);
        assert!(!unknown_plan.update_tray_hidden);
        assert!(!unknown_plan.quit_app);

        // 6. Main window closed without any open settings window does not request settings close.
        let main_only_plan = plan_dual_window_close(main_id, None, 100, true, false);
        assert_eq!(main_only_plan.target, DualWindowCloseTarget::MainWindow);
        assert!(main_only_plan.flush_main_draft);
        assert!(!main_only_plan.close_settings_window);
        assert!(main_only_plan.update_tray_hidden);
    }

    #[test]
    fn plan_settings_open_directly_covers_spawn_coalesce_and_focus_transitions() {
        let mut opening = false;
        let mut last_section = SettingsSection::Appearance;

        assert_eq!(
            plan_settings_open(
                false,
                &mut opening,
                &mut last_section,
                Some(SettingsSection::Workspaces)
            ),
            SettingsOpenAction::SpawnWindow(SettingsSection::Workspaces)
        );
        assert!(opening);
        assert_eq!(last_section, SettingsSection::Workspaces);

        // Rapid calls while opening coalesce and update `last_section` without spawning again.
        for section in [
            SettingsSection::Peers,
            SettingsSection::Engines,
            SettingsSection::Monitor,
        ] {
            assert_eq!(
                plan_settings_open(false, &mut opening, &mut last_section, Some(section)),
                SettingsOpenAction::CoalescedInFlight(section)
            );
            assert!(opening);
        }
        assert_eq!(last_section, SettingsSection::Monitor);

        // Once opened (`has_window == true`), `None` keeps `last_section`, `Some(...)` switches.
        opening = false;
        assert_eq!(
            plan_settings_open(true, &mut opening, &mut last_section, None),
            SettingsOpenAction::FocusAndSwitch(SettingsSection::Monitor)
        );
        assert_eq!(
            plan_settings_open(
                true,
                &mut opening,
                &mut last_section,
                Some(SettingsSection::Background)
            ),
            SettingsOpenAction::FocusAndSwitch(SettingsSection::Background)
        );
        assert_eq!(last_section, SettingsSection::Background);
    }

    #[test]
    fn pairing_countdown_predicate_enforces_zero_idle_repaint() {
        use workbench_core::peer::{IssuedPairingCode, PairingPayload};

        let issued = IssuedPairingCode {
            code: "sbpair1:test".into(),
            payload: PairingPayload {
                version: 1,
                host_id: "wb-local".into(),
                display_name: "Local".into(),
                cert_sha256: "a".repeat(64),
                endpoints: vec![],
                relay_url: None,
                nonce: "nonce-1".into(),
                expires_at_ms: 601_000,
            },
        };

        assert!(should_run_pairing_countdown(
            SettingsSection::Peers,
            true,
            Some(&issued),
            500_000
        ));
        assert!(!should_run_pairing_countdown(
            SettingsSection::Workspaces,
            true,
            Some(&issued),
            500_000
        ));
        assert!(!should_run_pairing_countdown(
            SettingsSection::Peers,
            false,
            Some(&issued),
            500_000
        ));
        assert!(!should_run_pairing_countdown(
            SettingsSection::Peers,
            true,
            None,
            500_000
        ));
        assert!(!should_run_pairing_countdown(
            SettingsSection::Peers,
            true,
            Some(&issued),
            601_000
        ));
    }

    #[test]
    fn project_default_harness_preferences_persist_and_reload_roundtrip() {
        let unique = format!(
            "sb-ws-harness-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let temp_dir = std::env::temp_dir().join(unique);
        let db_path = temp_dir.join("workbench.db");
        let pref_path = workspace_harness_prefs_path_for_db(&db_path);
        assert!(pref_path.ends_with(WORKSPACE_HARNESS_PREFS_FILE));
        assert!(load_project_default_harnesses(Some(&pref_path)).is_empty());

        let mut prefs = BTreeMap::new();
        prefs.insert("ws-1".to_string(), HarnessKind::Agy);
        prefs.insert("ws-2".to_string(), HarnessKind::Pi);
        persist_project_default_harnesses(&pref_path, &prefs).expect("persist workspace harnesses");

        let reloaded = load_project_default_harnesses(Some(&pref_path));
        assert_eq!(reloaded.get("ws-1").copied(), Some(HarnessKind::Agy));
        assert_eq!(reloaded.get("ws-2").copied(), Some(HarnessKind::Pi));
        assert_eq!(reloaded.get("ws-3").copied(), None);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn settings_snapshot_tracks_peer_status_transport_and_shared_workspace_toggles() {
        let store = WorkbenchStore::with_demo_data();
        let mut snap = SettingsSnapshot::from_store(&store, ThemeMode::Dark);

        let peer = PairedPeerRecord {
            host_id: "wb-remote-1".into(),
            display_name: "Office PC".into(),
            cert_sha256: "b".repeat(64),
            endpoints: vec!["100.64.0.2:9443".into()],
            relay_url: None,
            paired_at_ms: 100,
            revoked: false,
            updated_at_ms: 100,
        };
        snap.apply_event(SettingsEvent::PairedPeersUpdated(vec![peer.clone()]));
        assert_eq!(snap.peer_status_for(&peer), PeerConnectionStatus::Idle);

        snap.apply_event(SettingsEvent::PeerTransportUpdated {
            host_id: "wb-remote-1".into(),
            transport: PeerTransportKind::Relay,
        });
        assert_eq!(
            snap.peer_statuses
                .get("wb-remote-1")
                .and_then(|s| s.transport),
            Some(PeerTransportKind::Relay)
        );

        let err_ev = CoreEvent::Error {
            operation: "LoadRemoteHostThreads(wb-remote-1)".into(),
            message: "dial timeout".into(),
        };
        let mapped = filter_core_event_for_settings(&err_ev, &store, ThemeMode::Dark)
            .expect("remote host error should forward");
        snap.apply_event(mapped);
        assert_eq!(snap.peer_status_for(&peer), PeerConnectionStatus::Offline);
        assert_eq!(snap.peer_last_error_for("wb-remote-1"), Some("dial timeout"));

        let sw = SharedWorkspaceRecord {
            shared_workspace_id: "sws-demo-1".into(),
            project_id: "ws-1".into(),
            enabled: true,
            updated_at_ms: 200,
        };
        let shared_ev = CoreEvent::SharedWorkspaceUpdated {
            workspace: sw.clone(),
            workspaces: vec![sw],
        };
        let mapped_sw = filter_core_event_for_settings(&shared_ev, &store, ThemeMode::Dark)
            .expect("shared workspace toggle should forward");
        let res = snap.apply_event(mapped_sw);
        assert!(res.changed);
        assert!(res.feedback.is_some());
        assert_eq!(snap.shared_workspaces.len(), 1);
    }

    #[test]
    fn v4_12_and_v4_13_settings_nav_offsets_and_peer_lock_triggers() {
        // 1. All 8 Settings nav items match exact computed layout coordinates and never overlap.
        let expected_exact = [
            (SettingsSection::Appearance, 30.0),
            (SettingsSection::Engines, 66.0),
            (SettingsSection::Background, 102.0),
            (SettingsSection::Workspaces, 178.0),
            (SettingsSection::Archived, 214.0),
            (SettingsSection::Peers, 250.0),
            (SettingsSection::Usage, 326.0),
            (SettingsSection::Monitor, 362.0),
        ];
        let mut cursor_y = 0.0_f32;
        let mut derived = Vec::new();
        for (group_idx, group) in SettingsGroup::ALL.into_iter().enumerate() {
            if group_idx > 0 {
                cursor_y += SETTINGS_NAV_GROUP_OUTER_GAP;
            }
            cursor_y += SETTINGS_NAV_GROUP_HEADER_HEIGHT;
            for &section in group.sections() {
                cursor_y += SETTINGS_NAV_GROUP_INNER_GAP;
                derived.push((section, cursor_y));
                cursor_y += SETTINGS_NAV_ITEM_HEIGHT;
            }
        }
        assert_eq!(derived.as_slice(), expected_exact.as_slice());
        for (section, expected_y) in expected_exact {
            assert_eq!(
                settings_nav_indicator_y(section),
                expected_y,
                "settings_nav_indicator_y({section:?}) must stay aligned with nav rail layout"
            );
        }
        let ys: Vec<f32> = SettingsSection::ALL
            .into_iter()
            .map(settings_nav_indicator_y)
            .collect();
        for pair in ys.windows(2) {
            assert!(
                pair[1] - pair[0] >= SETTINGS_NAV_ITEM_HEIGHT + SETTINGS_NAV_GROUP_INNER_GAP,
                "nav items must not overlap: {} -> {}",
                pair[0],
                pair[1]
            );
        }

        // 2. PeerPaired, Online transition, and Relay connect emit lock feedback keys once per transition.
        let store = WorkbenchStore::with_demo_data();
        let mut snap = SettingsSnapshot::from_store(&store, ThemeMode::Dark);
        let peer = PairedPeerRecord {
            host_id: "wb-lock-01".into(),
            display_name: "Lock Test".into(),
            cert_sha256: "c".repeat(64),
            endpoints: vec!["100.64.0.9:9443".into()],
            relay_url: None,
            paired_at_ms: 100,
            revoked: false,
            updated_at_ms: 100,
        };
        let paired_ev = CoreEvent::PeerPaired {
            peer: peer.clone(),
            peers: vec![peer],
        };
        let mapped_paired = filter_core_event_for_settings(&paired_ev, &store, ThemeMode::Dark)
            .expect("PeerPaired forwards");
        let res_paired = snap.apply_event(mapped_paired);
        assert_eq!(res_paired.lock_feedback_keys, vec!["wb-lock-01".to_string()]);

        // Transitioning Offline -> Online triggers lock feedback once; repeated Online does not.
        let res_online = snap.apply_event(SettingsEvent::PeerHostStatusUpdated {
            host_id: "wb-lock-01".into(),
            status: PeerConnectionStatus::Online,
            last_error: None,
        });
        assert_eq!(res_online.lock_feedback_keys, vec!["wb-lock-01".to_string()]);
        let res_online_repeat = snap.apply_event(SettingsEvent::PeerHostStatusUpdated {
            host_id: "wb-lock-01".into(),
            status: PeerConnectionStatus::Online,
            last_error: None,
        });
        assert!(res_online_repeat.lock_feedback_keys.is_empty());

        // Relay false -> true triggers relay lock key once.
        let res_relay = snap.apply_event(SettingsEvent::PeerRelayStatusUpdated {
            relay_url: Some("wss://relay.example.com".into()),
            connected: true,
            message: "connected".into(),
        });
        assert_eq!(
            res_relay.lock_feedback_keys,
            vec![crate::theme::motion::PeerLockFeedbackState::RELAY_KEY.to_string()]
        );
        let res_relay_repeat = snap.apply_event(SettingsEvent::PeerRelayStatusUpdated {
            relay_url: Some("wss://relay.example.com".into()),
            connected: true,
            message: "connected".into(),
        });
        assert!(res_relay_repeat.lock_feedback_keys.is_empty());
    }

    #[test]
    fn wo_001_settings_forwards_models_loaded_and_merges_per_harness_catalog() {
        let store = WorkbenchStore::with_demo_data();
        let mut snap = SettingsSnapshot::from_store(&store, ThemeMode::Dark);
        let initial_codex_count = snap.models_for_harness(HarnessKind::Codex).len();
        assert!(initial_codex_count > 0);

        let agy_models = vec![
            ModelOption {
                id: "gemini-4-neon".into(),
                label: "Gemini 4 Neon".into(),
                harness: HarnessKind::Agy,
                context_window_tokens: Some(1_000_000),
                supports_image: Some(true),
                supported_thinking_levels: Vec::new(),
            },
            ModelOption {
                id: "claude-sonnet-4".into(),
                label: "Claude Sonnet 4".into(),
                harness: HarnessKind::Agy,
                context_window_tokens: Some(200_000),
                supports_image: Some(true),
                supported_thinking_levels: Vec::new(),
            },
        ];
        let core_ev = CoreEvent::ModelsLoaded {
            harness: HarnessKind::Agy,
            models: agy_models.clone(),
        };
        assert!(should_forward_core_event(&core_ev));
        let forwarded = filter_core_event_for_settings(&core_ev, &store, ThemeMode::Dark)
            .expect("ModelsLoaded must forward to Settings");
        let res = snap.apply_event(forwarded);
        assert!(res.changed);
        assert_eq!(snap.models_for_harness(HarnessKind::Agy), agy_models);
        assert_eq!(
            snap.models_for_harness(HarnessKind::Codex).len(),
            initial_codex_count,
            "updating Agy models must preserve Codex models"
        );
    }

    #[test]
    fn wo007_settings_forwards_archived_thread_events_and_nav_layout() {
        let mut store = WorkbenchStore::with_demo_data();
        let root_id = store.threads[0].id.clone();
        let (archived_ids, _) = store.archive_thread_local(&root_id, 1_766_500_000_000);
        assert!(!archived_ids.is_empty());

        let mut snap = SettingsSnapshot::from_store(&store, ThemeMode::Dark);
        assert_eq!(snap.archived_threads.len(), store.archived_threads.len());

        let archived_ev = CoreEvent::ArchivedThreadsLoaded(store.archived_threads.clone());
        assert!(should_forward_core_event(&archived_ev));
        let mapped = filter_core_event_for_settings(&archived_ev, &store, ThemeMode::Dark)
            .expect("ArchivedThreadsLoaded must forward to Settings");
        let _ = snap.apply_event(mapped);
        assert_eq!(snap.archived_threads.len(), store.archived_threads.len());

        let unarchived_ev = CoreEvent::ThreadUnarchived {
            root_thread_id: root_id,
            restored_threads: Vec::new(),
            archived_threads: Vec::new(),
        };
        assert!(should_forward_core_event(&unarchived_ev));
        let mapped_unarch = filter_core_event_for_settings(&unarchived_ev, &store, ThemeMode::Dark)
            .expect("ThreadUnarchived must forward to Settings");
        let res = snap.apply_event(mapped_unarch);
        assert!(res.changed);
        assert!(snap.archived_threads.is_empty());
    }

    #[test]
    fn wo_118_settings_event_routing_covers_workspace_removal_archive_purge_and_quota() {
        let store = WorkbenchStore::with_demo_data();
        let mut snap = SettingsSnapshot::from_store(&store, ThemeMode::Dark);

        let removed_ev = CoreEvent::WorkspaceRemoved {
            project_id: "ws-old".into(),
            migrated_threads: 3,
            projects: Vec::new(),
            shared_workspaces: Vec::new(),
        };
        assert!(should_forward_core_event(&removed_ev));
        let forwarded = filter_core_event_for_settings(&removed_ev, &store, ThemeMode::Dark)
            .expect("WorkspaceRemoved must forward to Settings");
        assert!(snap.apply_event(forwarded).changed);
        assert!(snap.workspaces.is_empty());

        let purged_ev = CoreEvent::ArchivedThreadsPurged {
            deleted_count: 2,
            archived_threads: Vec::new(),
        };
        assert!(should_forward_core_event(&purged_ev));
        assert!(matches!(
            filter_core_event_for_settings(&purged_ev, &store, ThemeMode::Dark),
            Some(SettingsEvent::ArchivedThreadsUpdated(ref list)) if list.is_empty()
        ));

        let codex_rl = CodexRateLimitsSnapshot {
            limit_id: Some("codex".into()),
            ..Default::default()
        };
        let rl_ev = CoreEvent::CodexRateLimitsUpdated(Some(codex_rl.clone()));
        assert!(should_forward_core_event(&rl_ev));
        let mapped_rl = filter_core_event_for_settings(&rl_ev, &store, ThemeMode::Dark)
            .expect("CodexRateLimitsUpdated must forward to Settings");
        assert!(snap.apply_event(mapped_rl).changed);
        assert_eq!(snap.codex_rate_limits, Some(codex_rl));

        for op in ["RemoveWorkspaceMigrateToUncategorized", "PurgeAllArchivedThreads"] {
            let err_ev = CoreEvent::Error {
                operation: op.into(),
                message: "simulated".into(),
            };
            assert!(should_forward_core_event(&err_ev));
        }
    }

    #[test]
    fn wo_119a2_settings_event_filter_forwards_peer_grant_and_permissioned_invite_events() {
        use workbench_core::peer::grant::{
            PAIRING_V2_VERSION, PairingV2Payload, PairingV2Summary, PeerCapabilities,
            PeerGrantDraft, encode_pairing_v2_code, generate_pairing_v2_secret_hex,
        };
        use workbench_core::peer::HostIdentity;

        let store = WorkbenchStore::with_demo_data();
        let mut snap = SettingsSnapshot::from_store(&store, ThemeMode::Dark);
        assert!(
            !snap.models_by_harness.is_empty(),
            "SettingsSnapshot must pre-group models_by_harness"
        );

        let mut allowed_models = BTreeMap::new();
        allowed_models.insert(HarnessKind::Codex, vec!["gpt-5.4".into()]);
        let draft = PeerGrantDraft {
            allowed_workspace_ids: vec!["sws-alpha".into()],
            allowed_harnesses: vec![HarnessKind::Codex],
            allowed_models: allowed_models.clone(),
            capabilities: PeerCapabilities::read_only(),
            expires_at_ms: None,
        };
        let host = HostIdentity::generate_ephemeral().expect("ephemeral host");
        let secret = generate_pairing_v2_secret_hex().expect("secret");
        let v2_code = encode_pairing_v2_code(&PairingV2Payload {
            version: PAIRING_V2_VERSION,
            invite_id: "inv-119a2".into(),
            secret: secret.clone(),
            issuer_host_id: host.host_id().to_string(),
            issuer_display_name: "Studio Host".into(),
            issuer_fp: host.cert_sha256().to_string(),
            endpoints: vec!["100.64.0.10:41234".into()],
            relay_url: None,
            expires_at_ms: 1_900_000_000_000,
            summary: PairingV2Summary::from_draft(&draft),
            grant_digest: draft.digest_hex(),
        })
        .expect("encode wbpair2");

        // 1. PermissionedPairingCodeGenerated forwards and populates generated_permissioned_invite without leaking secret.
        let gen_ev = CoreEvent::PermissionedPairingCodeGenerated {
            invite_id: "inv-119a2".into(),
            code: v2_code.clone(),
            expires_at_ms: 1_900_000_000_000,
            grant_digest: draft.digest_hex(),
        };
        assert!(should_forward_core_event(&gen_ev));
        let mapped_gen = filter_core_event_for_settings(&gen_ev, &store, ThemeMode::Dark)
            .expect("PermissionedPairingCodeGenerated must forward");
        let res_gen = snap.apply_event(mapped_gen);
        assert!(res_gen.changed);
        let inv = snap
            .generated_permissioned_invite
            .as_ref()
            .expect("invite stored in snapshot");
        assert_eq!(inv.invite_id, "inv-119a2");
        assert!(!inv.summary_text.contains(&secret));
        assert!(inv.summary_text.contains("1 个工作区"));

        // 2. PeerGrantsLoaded forwards and replaces peer_grants.
        let grant_v1 = PeerPermissionGrant {
            peer_id: "wb-peer-a".into(),
            grant_id: "pgr-1".into(),
            bound_fp: "a".repeat(64),
            version: 1,
            source_invite_id: Some("inv-119a2".into()),
            allowed_workspace_ids: vec!["sws-alpha".into()],
            allowed_harnesses: vec![HarnessKind::Codex],
            allowed_models: allowed_models.clone(),
            capabilities: PeerCapabilities::read_only(),
            expires_at_ms: None,
            revoked_at_ms: None,
            updated_at_ms: 1000,
        };
        let loaded_ev = CoreEvent::PeerGrantsLoaded {
            grants: vec![grant_v1.clone()],
        };
        assert!(should_forward_core_event(&loaded_ev));
        let mapped_loaded = filter_core_event_for_settings(&loaded_ev, &store, ThemeMode::Dark)
            .expect("PeerGrantsLoaded must forward");
        let res_loaded = snap.apply_event(mapped_loaded);
        assert!(res_loaded.changed);
        assert!(res_loaded.peer_grants_loaded);
        assert_eq!(snap.peer_grants.len(), 1);
        assert_eq!(snap.peer_grant_for("wb-peer-a").map(|g| g.version), Some(1));

        // 3. PeerGrantUpdated forwards and updates existing grant in place.
        let mut grant_v2 = grant_v1.clone();
        grant_v2.version = 2;
        grant_v2.capabilities.allow_send = true;
        let updated_ev = CoreEvent::PeerGrantUpdated {
            grant: grant_v2.clone(),
        };
        assert!(should_forward_core_event(&updated_ev));
        let mapped_updated = filter_core_event_for_settings(&updated_ev, &store, ThemeMode::Dark)
            .expect("PeerGrantUpdated must forward");
        let res_updated = snap.apply_event(mapped_updated);
        assert!(res_updated.changed);
        assert_eq!(snap.peer_grant_for("wb-peer-a").map(|g| g.version), Some(2));
        assert!(
            snap.peer_grant_for("wb-peer-a")
                .is_some_and(|g| g.capabilities.allow_send)
        );

        // 4. PeerGrantRevoked forwards and marks revoked_at_ms.
        let revoked_ev = CoreEvent::PeerGrantRevoked {
            peer_id: "wb-peer-a".into(),
        };
        assert!(should_forward_core_event(&revoked_ev));
        let mapped_revoked = filter_core_event_for_settings(&revoked_ev, &store, ThemeMode::Dark)
            .expect("PeerGrantRevoked must forward");
        let res_revoked = snap.apply_event(mapped_revoked);
        assert!(res_revoked.changed);
        assert_eq!(
            res_revoked.revoked_peer_grant_id.as_deref(),
            Some("wb-peer-a")
        );
        assert!(
            snap.peer_grant_for("wb-peer-a")
                .is_some_and(|g| g.revoked_at_ms.is_some())
        );

        // 5. UpdatePeerGrant version_conflict error forwards with conflict flag set.
        let conflict_ev = CoreEvent::Error {
            operation: "UpdatePeerGrant".into(),
            message: "version_conflict: expected version 1, actual version 2".into(),
        };
        assert!(should_forward_core_event(&conflict_ev));
        let mapped_conflict = filter_core_event_for_settings(&conflict_ev, &store, ThemeMode::Dark)
            .expect("UpdatePeerGrant conflict must forward");
        let res_conflict = snap.apply_event(mapped_conflict);
        assert!(res_conflict.peer_grant_version_conflict);
        assert!(res_conflict.failed_update_peer_grant_error.is_some());

        // 6. PeerInviteCancelled clears generated_permissioned_invite.
        let cancel_ev = CoreEvent::PeerInviteCancelled {
            invite_id: "inv-119a2".into(),
            cancelled: true,
        };
        assert!(should_forward_core_event(&cancel_ev));
        let mapped_cancel = filter_core_event_for_settings(&cancel_ev, &store, ThemeMode::Dark)
            .expect("PeerInviteCancelled must forward");
        let res_cancel = snap.apply_event(mapped_cancel);
        assert!(res_cancel.changed);
        assert!(snap.generated_permissioned_invite.is_none());
    }

    #[test]
    fn wo_125_settings_routes_long_session_policy_updated_and_defaults_disabled() {
        use workbench_core::model::LongSessionPhase;

        let default_snap = SettingsSnapshot::from_theme(ThemeMode::Dark);
        assert!(
            !default_snap.long_session_policy.enabled,
            "SettingsSnapshot must default long_session_policy to disabled"
        );
        assert_eq!(default_snap.long_session_policy.compact_threshold_permille, 750);
        assert_eq!(default_snap.long_session_policy.hard_threshold_permille, 850);
        assert_eq!(default_snap.long_session_policy.seamless_relay_after_compactions, 3);
        assert!(default_snap.long_session_policy.inject_fact_files);

        let store = WorkbenchStore::with_demo_data();
        let mut snap = SettingsSnapshot::from_store(&store, ThemeMode::Dark);
        assert!(!snap.long_session_policy.enabled);

        // High-frequency per-thread LongSessionPhaseUpdated events must NOT flood Settings.
        let phase_ev = CoreEvent::LongSessionPhaseUpdated {
            thread_id: "thr-1".into(),
            phase: LongSessionPhase::Draining {
                usage_permille: 760,
                active_children: 1,
            },
            compaction_count: 0,
        };
        assert!(!should_forward_core_event(&phase_ev));
        assert_eq!(
            filter_core_event_for_settings(&phase_ev, &store, ThemeMode::Dark),
            None
        );

        // LongSessionPolicyUpdated forwards cleanly and normalizes bounds when applied.
        let next_policy = LongSessionPolicyConfig {
            enabled: true,
            compact_threshold_permille: 650,
            hard_threshold_permille: 660,
            seamless_relay_after_compactions: 5,
            inject_fact_files: false,
        };
        let policy_ev = CoreEvent::LongSessionPolicyUpdated(next_policy);
        assert!(should_forward_core_event(&policy_ev));
        let forwarded = filter_core_event_for_settings(&policy_ev, &store, ThemeMode::Dark)
            .expect("LongSessionPolicyUpdated must forward to Settings");
        let res = snap.apply_event(forwarded);
        assert!(res.changed);
        assert!(snap.long_session_policy.enabled);
        assert_eq!(snap.long_session_policy.compact_threshold_permille, 650);
        assert_eq!(snap.long_session_policy.hard_threshold_permille, 700);
        assert_eq!(snap.long_session_policy.seamless_relay_after_compactions, 5);
        assert!(!snap.long_session_policy.inject_fact_files);

        // UpdateLongSessionPolicy errors also forward to Settings.
        let err_ev = CoreEvent::Error {
            operation: "UpdateLongSessionPolicy".into(),
            message: "sqlite busy".into(),
        };
        assert!(should_forward_core_event(&err_ev));
    }
}
