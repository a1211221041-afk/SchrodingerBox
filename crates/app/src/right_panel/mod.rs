//! Right inspector panel (`WO-051` v7.2):
//! - Clean 2-tab layout: `Library` (default dual-column 16:10 thumbnail gallery + list toggle)
//!   and `上下文` (Token window distribution bar + mounted files/skills/references with one-click
//!   removal + quick actions).
//! - Preserves `RightPanelTab` enum compatibility and lightweight pending-approval handling without
//!   redundant workspace file-tree / diff / child-compare / duplicate annotation or queue panels.

pub mod files;

use std::collections::{BTreeMap, BTreeSet};

use gpui::{
    AnyElement, Context, Entity, Hsla, InteractiveElement, IntoElement, ParentElement,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Task, WeakEntity, Window, div,
    prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::{Textarea, TextareaState};
use gpui_kit_assets::IconName;
use workbench_core::layout::{LayoutMetrics, RightPanelTab};
use workbench_core::model::{
    AgyBackgroundStatus, ApprovalDetail, DelegationBadge, HarnessKind, InteractionPayload,
    PendingInteractionKind, ThreadSummary, ToolPayload, ToolStatus, TranscriptItem, WorkbenchStore,
    infer_peer_transport_kind, sanitize_reference_short_label,
};
use workbench_core::theme::{SignalPriority, ThemeMode};

use crate::cards::render_unified_diff_file;
use crate::layout::WorkbenchShell;
use crate::right_panel::files::{
    AssetKind, GitRow, GitSnapshot, LibraryTabRenderProps, RightPanelFilesState,
    extract_at_file_mentions, render_library_tab,
};
use crate::settings::SettingsSection;
use crate::theme::{GpuiTheme, ToastTone};
use crate::thread::annotations::DiffAnchor;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Target {
    pub host: String,
    pub workspace: String,
    pub thread: String,
    pub interaction: String,
    pub remote: bool,
}

#[derive(Clone)]
pub(crate) struct Request {
    pub key: Target,
    pub name: String,
    pub title: String,
    pub subtitle: String,
    pub summary: String,
    pub kind: PendingInteractionKind,
}

fn local_host(store: &WorkbenchStore) -> String {
    store
        .local_host_identity
        .as_ref()
        .map_or_else(|| "local".into(), |id| id.host_id.clone())
}

impl Target {
    pub fn pending(&self, store: &WorkbenchStore) -> bool {
        if self.host.is_empty()
            || self.workspace.is_empty()
            || self.thread.is_empty()
            || self.interaction.is_empty()
        {
            return false;
        }
        requests(store)
            .iter()
            .any(|r| r.key == *self && r.kind == PendingInteractionKind::Approval)
    }
}

fn numbered_title(store: &WorkbenchStore, t: &ThreadSummary) -> String {
    if let Some(parent) = &t.parent_thread_id {
        let index = store
            .threads
            .iter()
            .filter(|s| s.parent_thread_id.as_ref() == Some(parent))
            .position(|s| s.id == t.id)
            .unwrap_or(0);
        format!("子会话 #{}", index + 1)
    } else {
        t.title.clone()
    }
}

pub(crate) fn requests(store: &WorkbenchStore) -> Vec<Request> {
    let mut result = Vec::new();
    let host_id = local_host(store);
    for t in &store.threads {
        for p in &t.pending_interactions {
            let name = numbered_title(store, t);
            let workspace = store
                .workspaces
                .iter()
                .find(|w| w.id == t.workspace_id)
                .map_or(t.workspace_id.as_str(), |w| w.name.as_str());
            result.push(Request {
                key: Target {
                    host: host_id.clone(),
                    workspace: t.workspace_id.clone(),
                    thread: t.id.clone(),
                    interaction: p.id.clone(),
                    remote: false,
                },
                title: if t.is_child_thread() {
                    format!("{name} · {}", t.title)
                } else {
                    t.title.clone()
                },
                name,
                subtitle: format!("本机 · {workspace} · {} · {}", t.harness.label(), p.id),
                summary: p.summary.clone(),
                kind: p.kind,
            });
        }
    }
    for (host, state) in &store.remote_host_states {
        if store
            .paired_peers
            .iter()
            .any(|p| p.host_id == *host && p.revoked)
        {
            continue;
        }
        for p in &state.pending_interactions {
            if p.host_id != *host {
                continue;
            }
            result.push(Request {
                key: Target {
                    host: host.clone(),
                    workspace: p.shared_workspace_id.clone(),
                    thread: p.thread_id.clone(),
                    interaction: p.interaction_id.clone(),
                    remote: true,
                },
                title: p.thread_title.clone(),
                name: p.thread_title.clone(),
                subtitle: format!(
                    "{} · {} · {} · {}",
                    store.peer_display_name(host),
                    p.shared_workspace_id,
                    p.harness.label(),
                    p.interaction_id
                ),
                summary: p.summary.clone(),
                kind: p.kind,
            });
        }
    }
    result.sort_by_key(|r| r.kind != PendingInteractionKind::Approval);
    result
}

pub(crate) fn children(store: &WorkbenchStore) -> Vec<&ThreadSummary> {
    let Some(main) = store
        .active_display_thread()
        .filter(|_| store.active_remote_thread.is_none() && !store.is_viewing_archived_thread())
    else {
        return vec![];
    };
    store
        .threads
        .iter()
        .filter(|t| {
            t.parent_thread_id.as_deref() == Some(&main.id)
                || main.parent_thread_id.as_deref() == Some(&t.id)
        })
        .collect()
}

pub(crate) struct ReadingPosition {
    pub top: Option<(String, f32)>,
    pub selections: Vec<(std::ops::Range<usize>, bool)>,
    pub tail_limit: usize,
}

/// Unified right inspector page (`005` / E1):
/// - Permanent 2 tabs: `Library` ("文件库") and `Context` ("上下文").
/// - Temporary subpages with `‹ 返回` header: `Changes`, `Family`, `Background`, `Pending`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InspectorPage {
    #[default]
    Library,
    Context,
    Changes,
    Family,
    Background,
    Pending,
}

impl InspectorPage {
    pub const PERMANENT: [Self; 2] = [Self::Library, Self::Context];

    pub const fn is_permanent(self) -> bool {
        matches!(self, Self::Library | Self::Context)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Library => "文件库",
            Self::Context => "上下文",
            Self::Changes => "改动",
            Self::Family => "关联会话",
            Self::Background => "后台任务",
            Self::Pending => "待处理",
        }
    }

    pub const fn to_core_tab(self) -> RightPanelTab {
        match self {
            Self::Library => RightPanelTab::Files,
            Self::Changes => RightPanelTab::Changes,
            Self::Context | Self::Family | Self::Background | Self::Pending => {
                RightPanelTab::Session
            }
        }
    }

    pub const fn from_core_tab(tab: RightPanelTab) -> Self {
        match tab {
            RightPanelTab::Files => Self::Library,
            RightPanelTab::Changes => Self::Changes,
            RightPanelTab::Session => Self::Context,
        }
    }
}

/// Source selector inside the `Changes` inspector page (`005` / E2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChangeSource {
    #[default]
    Confirmed,
    Git,
}

#[derive(Default)]
pub(crate) struct PanelState {
    pub selected: Option<Request>,
    pub receipts: BTreeMap<Target, String>,
    pub decision_timeout: Option<Task<()>>,
    pub submitting: Option<Target>,
    pub reasons: BTreeMap<Target, Entity<TextareaState>>,
    pub expanded_reason: Option<Target>,
    pub child: Option<String>,
    pub positions: BTreeMap<String, ReadingPosition>,
    pub pages: BTreeMap<String, Vec<TranscriptItem>>,
    pub fetching: BTreeSet<String>,
    pub older: BTreeMap<String, i64>,
    pub scrolls: BTreeMap<String, ScrollHandle>,
    pub change_source: ChangeSource,
    pub focus_change_path: Option<String>,
    pub git_request_gen: u64,
    pub changes_revision: u64,
    pub presented_changes: Option<(String, u64)>,
    pub dir: Option<String>,
    pub row: Option<GitRow>,
    pub extra_lines: usize,
    pub snapshot: Option<Result<GitSnapshot, String>>,
    pub git_task: Option<Task<()>>,
    pub editors: BTreeMap<String, (DiffAnchor, Entity<TextareaState>)>,
    pub watching: Option<String>,
    pub checking: Option<Task<()>>,
    pub current_lines: BTreeMap<String, Option<DiffAnchor>>,
}

impl PanelState {
    pub fn transcript<'a>(&'a self, t: &'a ThreadSummary) -> &'a [TranscriptItem] {
        self.pages
            .get(&t.id)
            .map_or(t.transcript.as_slice(), Vec::as_slice)
    }

    pub fn detail<'a>(
        &'a self,
        store: &'a WorkbenchStore,
        key: &Target,
    ) -> Option<&'a ApprovalDetail> {
        let items = if key.remote {
            let view = store.active_remote_thread().filter(|r| {
                r.host_id == key.host
                    && r.shared_workspace_id == key.workspace
                    && r.summary.thread_id == key.thread
            })?;
            &view.thread.transcript[..]
        } else {
            let t = store
                .threads
                .iter()
                .find(|t| t.id == key.thread && t.workspace_id == key.workspace)?;
            self.transcript(t)
        };
        items.iter().rev().find_map(|item| match item {
            TranscriptItem::Interaction { card, .. }
                if card.id == key.interaction && card.is_pending() =>
            {
                match &card.payload {
                    InteractionPayload::Approval(detail) => Some(detail),
                    _ => None,
                }
            }
            _ => None,
        })
    }
}

/// Backward-compatible type alias unified directly with `workbench_core::layout::RightPanelTab`.
pub type RightPanelViewTab = RightPanelTab;

pub struct RightPanelRenderProps<'a> {
    pub metrics: &'a LayoutMetrics,
    pub inspector_page: InspectorPage,
    pub return_page: Option<InspectorPage>,
    pub store: &'a WorkbenchStore,
    pub confirmed_slash: Option<&'a crate::composer::slash::ConfirmedSlashCommand>,
    pub collapsed_diff_files: &'a BTreeSet<String>,
    pub agy_background_expanded: bool,
    pub has_blocking_overlay: bool,
    pub files: &'a RightPanelFilesState,
    pub library_search_input: &'a gpui::Entity<gpui_component::input::InputState>,
    pub copied_key: Option<&'a str>,
    pub focus_rings: &'a crate::theme::FocusRingRegistry,
    pub shell: WeakEntity<WorkbenchShell>,
}

/// Pure, unified session-context snapshot (`V4-20` & `V4-21`).
///
/// Strictly resolves against `store.active_display_thread()` and `store.active_remote_thread()`
/// so remote threads never display leaked local workspace, agy background, or child-thread state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RightPanelSessionContext {
    pub is_remote: bool,
    pub harness: HarnessKind,
    pub model_thinking_label: Option<String>,
    pub execution_mode_label: String,
    pub host_label: String,
    pub project_label: String,
    pub project_subpath: Option<String>,
    pub branch_label: String,
    pub branch_base_ref: Option<String>,
    pub session_id: Option<String>,
    pub native_session_id: Option<String>,
    pub native_session_file: Option<String>,
    pub fork_summary: Option<String>,
    pub parent_thread: Option<SessionLinkItem>,
    pub child_threads: Vec<SessionLinkItem>,
    pub agy_background: Option<AgyBackgroundStatus>,
    pub running_tools: Vec<RunningToolItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionLinkItem {
    pub thread_id: String,
    pub title: String,
    pub harness: HarnessKind,
    pub status_label: String,
    pub clickable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningToolItem {
    pub tool_item_id: String,
    pub tool_name: String,
    pub summary: String,
}

/// Builds a truthful, zero-leakage session context snapshot from `store`.
pub fn build_session_context(store: &WorkbenchStore) -> RightPanelSessionContext {
    let active_remote = store.active_remote_thread();
    let active_thread = store.active_display_thread();
    let is_remote = active_remote.is_some();
    let harness = store.active_harness();

    let model_thinking_label = active_thread.and_then(|t| {
        let model = t.model_id.as_deref().filter(|s| !s.trim().is_empty());
        let thinking = t.thinking_level.map(|lvl| lvl.label());
        match (model, thinking) {
            (Some(m), Some(th)) => Some(format!("{m} · {th}")),
            (Some(m), None) => Some(m.to_string()),
            (None, Some(th)) => Some(th.to_string()),
            (None, None) => None,
        }
    });

    let worktree = if !is_remote {
        active_thread.and_then(|t| store.thread_worktree_for(&t.id))
    } else {
        None
    };

    let execution_mode_label = if is_remote {
        "远程实时订阅（只读文件）".to_string()
    } else if harness == HarnessKind::Agy {
        match store.active_agy_mode_view() {
            Some(view) => {
                let label = view
                    .available_modes
                    .iter()
                    .find(|m| m.id == view.mode_id)
                    .map(|m| m.name.as_str())
                    .unwrap_or(view.mode_id.as_str());
                if view.is_confirmed {
                    format!("{label}（ACP 已确认）")
                } else {
                    format!("{label}（草稿预设）")
                }
            }
            None => "默认".to_string(),
        }
    } else if worktree.is_some() {
        "Worktree 隔离".to_string()
    } else {
        "标准会话".to_string()
    };

    let host_label = if let Some(remote) = active_remote {
        let transport = store
            .paired_peers
            .iter()
            .find(|p| p.host_id == remote.host_id)
            .map(|p| infer_peer_transport_kind(p).label());
        match transport {
            Some(t) => format!("{} ({}) · {t}", remote.host_display_name, remote.host_id),
            None => format!("{} ({})", remote.host_display_name, remote.host_id),
        }
    } else if let Some(ref local_id) = store.local_host_identity {
        format!("本机 · {}", local_id.host_id)
    } else {
        "本机 (Local)".to_string()
    };

    let local_workspace = if !is_remote {
        store.active_thread_workspace()
    } else {
        None
    };

    let (project_label, project_subpath) = if let Some(remote) = active_remote {
        (remote.shared_workspace_id.clone(), None)
    } else if let Some(ws) = local_workspace {
        (ws.name.clone(), Some(ws.path.clone()))
    } else {
        ("未选择工作区".to_string(), None)
    };

    let (branch_label, branch_base_ref) = if is_remote {
        ("远端工作区".to_string(), None)
    } else if let Some(wt) = worktree {
        (wt.branch.clone(), wt.base_ref.clone())
    } else if local_workspace.is_some() {
        ("主工作区（未绑定 Worktree）".to_string(), None)
    } else {
        ("-".to_string(), None)
    };

    let session_id = if let Some(remote) = active_remote {
        Some(remote.summary.thread_id.clone())
    } else {
        active_thread.map(|t| t.id.clone())
    };

    let native_session_id = if let Some(remote) = active_remote {
        Some(format!(
            "thread://{}/{}",
            remote.host_id, remote.summary.thread_id
        ))
    } else {
        active_thread
            .and_then(|t| t.native_session_id.as_deref())
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
    };

    let native_session_file = if !is_remote {
        active_thread
            .and_then(|t| store.native_session_file_for(&t.id))
            .map(str::to_string)
    } else {
        None
    };

    let fork_summary = if !is_remote {
        active_thread
            .and_then(|t| store.thread_fork_for(&t.id))
            .map(workbench_core::model::format_fork_origin_summary)
    } else {
        None
    };

    let parent_thread = active_thread.and_then(|t| {
        let pid = t.parent_thread_id.as_deref()?.trim();
        if pid.is_empty() {
            return None;
        }
        if let Some(remote) = active_remote {
            let remote_parent = store
                .remote_host_states
                .get(&remote.host_id)
                .and_then(|st| {
                    st.threads
                        .iter()
                        .find(|cand| cand.thread_id == pid)
                });
            if let Some(parent) = remote_parent {
                Some(SessionLinkItem {
                    thread_id: parent.thread_id.clone(),
                    title: parent.title.clone(),
                    harness: parent.harness,
                    status_label: parent.state.label().to_string(),
                    clickable: true,
                })
            } else {
                Some(SessionLinkItem {
                    thread_id: pid.to_string(),
                    title: format!("远端父会话 {pid}"),
                    harness: t.harness,
                    status_label: "远端".to_string(),
                    clickable: false,
                })
            }
        } else if let Some(parent) = store.threads.iter().find(|cand| cand.id == pid) {
            Some(SessionLinkItem {
                thread_id: parent.id.clone(),
                title: parent.title.clone(),
                harness: parent.harness,
                status_label: parent.state.label().to_string(),
                clickable: true,
            })
        } else {
            Some(SessionLinkItem {
                thread_id: pid.to_string(),
                title: pid.to_string(),
                harness: t.harness,
                status_label: "已归档".to_string(),
                clickable: false,
            })
        }
    });

    let child_threads = if let Some(remote) = active_remote {
        store
            .remote_host_states
            .get(&remote.host_id)
            .map(|st| {
                st.threads
                    .iter()
                    .filter(|cand| {
                        cand.parent_thread_id.as_deref() == Some(remote.summary.thread_id.as_str())
                    })
                    .map(|child| SessionLinkItem {
                        thread_id: child.thread_id.clone(),
                        title: child.title.clone(),
                        harness: child.harness,
                        status_label: child.state.label().to_string(),
                        clickable: true,
                    })
                    .collect()
            })
            .unwrap_or_default()
    } else if let Some(current) = active_thread {
        store
            .threads
            .iter()
            .filter(|cand| cand.parent_thread_id.as_deref() == Some(current.id.as_str()))
            .map(|child| {
                let badge = child
                    .delegation_badge()
                    .map(DelegationBadge::label)
                    .unwrap_or_else(|| child.state.label());
                SessionLinkItem {
                    thread_id: child.id.clone(),
                    title: child.title.clone(),
                    harness: child.harness,
                    status_label: badge.to_string(),
                    clickable: true,
                }
            })
            .collect()
    } else {
        Vec::new()
    };

    let agy_background = if !is_remote {
        active_thread
            .filter(|t| t.harness == HarnessKind::Agy)
            .and_then(|t| store.agy_background_status_for(&t.id))
            .cloned()
    } else {
        None
    };

    let running_tools = active_thread
        .map(|t| {
            t.transcript
                .iter()
                .filter_map(|item| match item {
                    TranscriptItem::ToolCall(rec) if rec.status == ToolStatus::Running => {
                        Some(RunningToolItem {
                            tool_item_id: rec.id.clone(),
                            tool_name: rec.tool_name.clone(),
                            summary: rec.collapsed_summary(),
                        })
                    }
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();

    RightPanelSessionContext {
        is_remote,
        harness,
        model_thinking_label,
        execution_mode_label,
        host_label,
        project_label,
        project_subpath,
        branch_label,
        branch_base_ref,
        session_id,
        native_session_id,
        native_session_file,
        fork_summary,
        parent_thread,
        child_threads,
        agy_background,
        running_tools,
    }
}

// ============================================================================
// WO-051: Context Tab Domain Models (Token Window Breakdown + Mounted Context)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenSegmentKind {
    System,
    History,
    ToolOutput,
    CodeReference,
}

impl TokenSegmentKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::System => "系统指令",
            Self::History => "历史对话",
            Self::ToolOutput => "工具输出",
            Self::CodeReference => "代码引用",
        }
    }

    pub fn color(self, theme: &GpuiTheme) -> Hsla {
        match self {
            Self::System => theme.brand,
            Self::History => theme.signal(SignalPriority::Running).dot,
            Self::ToolOutput => theme.good,
            Self::CodeReference => theme.text_muted,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextTokenSegment {
    pub kind: TokenSegmentKind,
    pub tokens: u64,
}

/// Source of the reported context window limit (`005` / E5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenWindowSource {
    HarnessReported,
    ModelCatalog,
    Unknown,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContextTokenBreakdown {
    pub total_tokens: u64,
    pub window_tokens: u64,
    pub window_source: TokenWindowSource,
    pub utilization_pct: f32,
    pub is_estimated: bool,
    pub segments_estimated: bool,
    pub segments: [ContextTokenSegment; 4],
}

/// Origin of a mounted context item (`005` / E5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountedContextOrigin {
    DraftAttachment,
    ConfirmedSlash,
    DraftText,
    History,
}

/// Action semantics for a mounted context item (`005` / E5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountedContextAction {
    /// Truly removes the item from the next-send draft payload.
    Remove,
    /// Focuses and locates the text mention inside the composer textarea.
    Locate,
    /// Hides a historical record in the current view only (never alters history or tokens).
    Hide,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MountedContextKind {
    File { path: String },
    Skill { name: String },
    ThreadRef { uri: String, is_draft: bool },
    DraftImage { attachment_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountedContextItem {
    pub key: String,
    pub label: String,
    pub badge: &'static str,
    pub icon: IconName,
    pub origin: MountedContextOrigin,
    pub action: MountedContextAction,
    pub locate_needle: Option<String>,
    pub kind: MountedContextKind,
}

/// Formats integer token counts with thousands separators (`12,460`, `128,000`).
pub fn format_tokens_with_commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, ch) in s.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

/// Extracts `/skill` or `$skill` identifiers mentioned in drafts or user messages.
pub fn extract_skill_mentions(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let ch = bytes[i];
        if (ch == b'/' || ch == b'$')
            && (i == 0 || bytes[i - 1].is_ascii_whitespace())
        {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() {
                let b = bytes[end];
                if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' {
                    end += 1;
                } else {
                    break;
                }
            }
            if end > start {
                let next_is_sep = end == bytes.len()
                    || bytes[end].is_ascii_whitespace()
                    || matches!(bytes[end], b',' | b'.' | b':' | b';');
                let token = &text[start..end];
                // Exclude filesystem paths like `/usr/bin` and single-char noise.
                if next_is_sep
                    && token.len() >= 2
                    && token.len() <= 48
                    && !token.chars().all(|c| c.is_ascii_digit())
                    && !out.iter().any(|existing| existing == token)
                {
                    out.push(token.to_string());
                }
            }
            i = end;
            continue;
        }
        i += 1;
    }
    out
}

/// Builds a unique scope key for view-only dismissed history items (`005` / E5).
pub fn context_dismiss_scope_key(store: &WorkbenchStore) -> String {
    if let Some(remote) = store.active_remote_thread() {
        format!(
            "remote::{}::{}::{}",
            remote.host_id, remote.shared_workspace_id, remote.summary.thread_id
        )
    } else if let Some(tid) = store.active_thread_id.as_deref() {
        format!("local::{tid}")
    } else {
        format!("draft::{}", store.active_workspace_id)
    }
}

/// Collects all mounted files, Skills, thread references, and draft images for the active session,
/// cleanly separating editable next-send draft items from view-only historical records (`005` / E5).
pub fn collect_mounted_context_items(
    store: &WorkbenchStore,
    confirmed_slash: Option<&crate::composer::slash::ConfirmedSlashCommand>,
    dismissed_history: Option<&BTreeSet<String>>,
) -> Vec<MountedContextItem> {
    let is_hidden_history = |k: &str| dismissed_history.is_some_and(|set| set.contains(k));
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut items: Vec<MountedContextItem> = Vec::new();

    let draft_key = store.active_composer_draft_key();
    let active_thread = store.active_display_thread();
    let draft_text = store.draft_for(draft_key.as_deref());

    // 1. Active confirmed slash command chip (real removable draft item).
    if let Some(cmd) = confirmed_slash {
        let key = format!("draft:slash:{}", cmd.name.to_ascii_lowercase());
        if seen.insert(key.clone()) {
            items.push(MountedContextItem {
                key,
                label: format!("指令 · {}", cmd.display_command()),
                badge: "指令",
                icon: IconName::Sparkles,
                origin: MountedContextOrigin::ConfirmedSlash,
                action: MountedContextAction::Remove,
                locate_needle: None,
                kind: MountedContextKind::Skill {
                    name: cmd.name.clone(),
                },
            });
        }
    }

    // 2. Active composer draft thread references (real removable draft items).
    for reference in store.draft_references_for(draft_key.as_deref()) {
        let key = format!("draft:ref:{}", reference.uri);
        if !seen.insert(key.clone()) {
            continue;
        }
        items.push(MountedContextItem {
            key,
            label: sanitize_reference_short_label(&reference.title),
            badge: "引用",
            icon: IconName::MessageSquare,
            origin: MountedContextOrigin::DraftAttachment,
            action: MountedContextAction::Remove,
            locate_needle: None,
            kind: MountedContextKind::ThreadRef {
                uri: reference.uri.clone(),
                is_draft: true,
            },
        });
    }

    // 3. Active composer draft image attachments (real removable draft items).
    for att in store.draft_images_for(draft_key.as_deref()) {
        let key = format!("draft:img:{}", att.id);
        if !seen.insert(key.clone()) {
            continue;
        }
        items.push(MountedContextItem {
            key,
            label: att.display_name(),
            badge: "图片",
            icon: IconName::Palette,
            origin: MountedContextOrigin::DraftAttachment,
            action: MountedContextAction::Remove,
            locate_needle: None,
            kind: MountedContextKind::DraftImage {
                attachment_id: att.id.clone(),
            },
        });
    }

    // 4. Draft inline text mentions (`@file` or `/skill`) -> Locate in composer, never fake-remove.
    for skill in extract_skill_mentions(draft_text) {
        let key = format!("draft_text:skill:{}", skill.to_ascii_lowercase());
        if !seen.insert(key.clone()) {
            continue;
        }
        let needle = if draft_text.contains(&format!("/{skill}")) {
            format!("/{skill}")
        } else {
            format!("${skill}")
        };
        items.push(MountedContextItem {
            key,
            label: format!("Skill · /{skill}"),
            badge: "草稿文本",
            icon: IconName::Sparkles,
            origin: MountedContextOrigin::DraftText,
            action: MountedContextAction::Locate,
            locate_needle: Some(needle),
            kind: MountedContextKind::Skill { name: skill },
        });
    }
    for path in extract_at_file_mentions(draft_text) {
        let norm = path.replace('\\', "/");
        let key = format!("draft_text:file:{}", norm.to_ascii_lowercase());
        if !seen.insert(key.clone()) {
            continue;
        }
        let icon = AssetKind::from_path(&norm).icon_name();
        items.push(MountedContextItem {
            key,
            label: norm.clone(),
            badge: "草稿文本",
            icon,
            origin: MountedContextOrigin::DraftText,
            action: MountedContextAction::Locate,
            locate_needle: Some(format!("@{path}")),
            kind: MountedContextKind::File { path: norm },
        });
    }

    // 5. Historical transcript Skills, references, and read/mentioned files -> View-only Hide.
    if let Some(thread) = active_thread {
        let mut hist_files: Vec<String> = Vec::new();
        for item in &thread.transcript {
            match item {
                TranscriptItem::UserMessage {
                    content,
                    references,
                    ..
                } => {
                    for skill in extract_skill_mentions(content) {
                        let key = format!("hist:skill:{}", skill.to_ascii_lowercase());
                        if is_hidden_history(&key) || !seen.insert(key.clone()) {
                            continue;
                        }
                        items.push(MountedContextItem {
                            key,
                            label: format!("Skill · /{skill}"),
                            badge: "Skill",
                            icon: IconName::Sparkles,
                            origin: MountedContextOrigin::History,
                            action: MountedContextAction::Hide,
                            locate_needle: None,
                            kind: MountedContextKind::Skill { name: skill },
                        });
                    }
                    hist_files.extend(extract_at_file_mentions(content));
                    for reference in references {
                        let key = format!("hist:ref:{}", reference.uri);
                        if is_hidden_history(&key) || !seen.insert(key.clone()) {
                            continue;
                        }
                        items.push(MountedContextItem {
                            key,
                            label: sanitize_reference_short_label(&reference.title),
                            badge: "引用",
                            icon: IconName::MessageSquare,
                            origin: MountedContextOrigin::History,
                            action: MountedContextAction::Hide,
                            locate_needle: None,
                            kind: MountedContextKind::ThreadRef {
                                uri: reference.uri.clone(),
                                is_draft: false,
                            },
                        });
                    }
                }
                TranscriptItem::ToolCall(rec) => {
                    if let ToolPayload::ReadResult { path, .. } = &rec.payload {
                        hist_files.push(path.clone());
                    }
                }
                _ => {}
            }
        }
        for path in hist_files {
            let norm = path.replace('\\', "/");
            let key = format!("hist:file:{}", norm.to_ascii_lowercase());
            if is_hidden_history(&key) || !seen.insert(key.clone()) {
                continue;
            }
            let icon = AssetKind::from_path(&norm).icon_name();
            items.push(MountedContextItem {
                key,
                label: norm.clone(),
                badge: "文件",
                icon,
                origin: MountedContextOrigin::History,
                action: MountedContextAction::Hide,
                locate_needle: None,
                kind: MountedContextKind::File { path: norm },
            });
        }
    }

    items
}

/// Computes the 4-bucket Token context window distribution for the active session (`005` / E5).
/// Hiding history records in the UI view NEVER alters token estimates or reported metrics.
/// When neither harness metrics nor model catalog reports a context window, reports `Unknown`
/// (`window_tokens = 0`) instead of fabricating a 128K window.
pub fn compute_context_token_breakdown(
    store: &WorkbenchStore,
    _dismissed: Option<&BTreeSet<String>>,
) -> ContextTokenBreakdown {
    let metrics = store.active_turn_metrics();
    let (window_tokens, window_source) = if let Some(w) = metrics.context_window_tokens.filter(|&w| w > 0) {
        (w, TokenWindowSource::HarnessReported)
    } else if let Some(w) = store
        .selected_model()
        .and_then(|m| m.context_window_tokens)
        .filter(|&w| w > 0)
    {
        (w, TokenWindowSource::ModelCatalog)
    } else {
        (0, TokenWindowSource::Unknown)
    };

    // Always compute from real session content (ignore UI-hidden history records).
    let mounted = collect_mounted_context_items(store, None, None);
    let mut history_chars: u64 = 0;
    let mut tool_chars: u64 = 0;
    let mut ref_chars: u64 = (mounted.len() as u64) * 3_200;

    if let Some(thread) = store.active_display_thread() {
        for item in &thread.transcript {
            match item {
                TranscriptItem::UserMessage {
                    content,
                    annotations,
                    references,
                    images,
                    ..
                } => {
                    history_chars += content.len() as u64;
                    for ann in annotations {
                        ref_chars += (ann.quote.len() + ann.note.len()) as u64;
                    }
                    ref_chars += (references.len() as u64) * 2_000;
                    ref_chars += (images.len() as u64) * 3_500;
                }
                TranscriptItem::AssistantMessage { content, .. } => {
                    history_chars += content.len() as u64;
                }
                TranscriptItem::ToolCall(rec) => {
                    tool_chars += rec.summary.len() as u64;
                    match &rec.payload {
                        ToolPayload::Command {
                            command, output, ..
                        } => {
                            tool_chars += (command.len() + output.len()) as u64;
                        }
                        ToolPayload::Diff { files } => {
                            for f in files {
                                tool_chars += f.path.len() as u64;
                                for h in &f.hunks {
                                    for l in &h.lines {
                                        tool_chars += l.content.len() as u64;
                                    }
                                }
                            }
                        }
                        ToolPayload::ReadResult { path, preview, .. } => {
                            ref_chars += (path.len() + preview.len()) as u64;
                        }
                        ToolPayload::Text { detail } => {
                            tool_chars += detail.len() as u64;
                        }
                    }
                }
                TranscriptItem::Interaction { card, .. } => {
                    history_chars += card.summary.len() as u64;
                }
                TranscriptItem::SystemNotice { content, .. } => {
                    history_chars += content.len() as u64;
                }
            }
        }
    }

    let chars_to_tokens = |c: u64| c.div_ceil(4);
    let est_history = chars_to_tokens(history_chars);
    let est_tool = chars_to_tokens(tool_chars);
    let est_ref = chars_to_tokens(ref_chars);
    let has_content = est_history > 0 || est_tool > 0 || est_ref > 0;
    let est_system = if has_content { 2_400 } else { 0 };

    let (total_tokens, is_estimated, segments) = if let Some(reported) = metrics.context_used_tokens
    {
        if reported == 0 {
            (
                0,
                false,
                [
                    ContextTokenSegment {
                        kind: TokenSegmentKind::System,
                        tokens: 0,
                    },
                    ContextTokenSegment {
                        kind: TokenSegmentKind::History,
                        tokens: 0,
                    },
                    ContextTokenSegment {
                        kind: TokenSegmentKind::ToolOutput,
                        tokens: 0,
                    },
                    ContextTokenSegment {
                        kind: TokenSegmentKind::CodeReference,
                        tokens: 0,
                    },
                ],
            )
        } else {
            let w_sys = est_system.max(1_600);
            let w_hist = est_history.max(1);
            let w_tool = est_tool;
            let w_ref = est_ref;
            let weight_sum = (w_sys + w_hist + w_tool + w_ref).max(1);

            let sys_t = (reported.saturating_mul(w_sys)) / weight_sum;
            let tool_t = (reported.saturating_mul(w_tool)) / weight_sum;
            let ref_t = (reported.saturating_mul(w_ref)) / weight_sum;
            let hist_t = reported.saturating_sub(sys_t + tool_t + ref_t);

            (
                reported,
                false,
                [
                    ContextTokenSegment {
                        kind: TokenSegmentKind::System,
                        tokens: sys_t,
                    },
                    ContextTokenSegment {
                        kind: TokenSegmentKind::History,
                        tokens: hist_t,
                    },
                    ContextTokenSegment {
                        kind: TokenSegmentKind::ToolOutput,
                        tokens: tool_t,
                    },
                    ContextTokenSegment {
                        kind: TokenSegmentKind::CodeReference,
                        tokens: ref_t,
                    },
                ],
            )
        }
    } else {
        let total = est_system + est_history + est_tool + est_ref;
        (
            total,
            true,
            [
                ContextTokenSegment {
                    kind: TokenSegmentKind::System,
                    tokens: est_system,
                },
                ContextTokenSegment {
                    kind: TokenSegmentKind::History,
                    tokens: est_history,
                },
                ContextTokenSegment {
                    kind: TokenSegmentKind::ToolOutput,
                    tokens: est_tool,
                },
                ContextTokenSegment {
                    kind: TokenSegmentKind::CodeReference,
                    tokens: est_ref,
                },
            ],
        )
    };

    let utilization_pct = if window_tokens == 0 {
        0.0
    } else {
        (((total_tokens as f64) * 100.0) / (window_tokens as f64)).clamp(0.0, 100.0) as f32
    };

    ContextTokenBreakdown {
        total_tokens,
        window_tokens,
        window_source,
        utilization_pct,
        is_estimated,
        segments_estimated: true,
        segments,
    }
}

fn build_session_summary_markdown(store: &WorkbenchStore) -> String {
    let ctx = build_session_context(store);
    let mut out = String::new();
    let title = store
        .active_display_thread()
        .map(|t| t.title.as_str())
        .unwrap_or("新会话草稿");
    out.push_str(&format!("# {title}\n\n"));
    out.push_str(&format!("- 引擎：{}\n", ctx.harness.label()));
    if let Some(ref model) = ctx.model_thinking_label {
        out.push_str(&format!("- 模型：{model}\n"));
    }
    out.push_str(&format!("- 项目：{}\n", ctx.project_label));
    if let Some(ref path) = ctx.project_subpath {
        out.push_str(&format!("- 路径：{path}\n"));
    }
    out.push_str(&format!("- 分支：{}\n\n", ctx.branch_label));

    if let Some(thread) = store.active_display_thread() {
        for item in &thread.transcript {
            match item {
                TranscriptItem::UserMessage {
                    content, timestamp, ..
                } => {
                    out.push_str(&format!("## 用户 ({timestamp})\n{content}\n\n"));
                }
                TranscriptItem::AssistantMessage {
                    content, timestamp, ..
                } => {
                    out.push_str(&format!("## 助手 ({timestamp})\n{content}\n\n"));
                }
                _ => {}
            }
        }
    }
    out
}

// ============================================================================
// Shared Styling Helpers & Main Right Panel Entry Point
// ============================================================================

fn action(
    theme: &GpuiTheme,
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
) -> gpui::Stateful<gpui::Div> {
    let id: SharedString = id.into();
    let label: SharedString = label.into();
    div()
        .id(id)
        .h(px(30.))
        .px(px(8.))
        .min_w(px(0.))
        .flex()
        .items_center()
        .rounded(theme.r_md)
        .text_size(px(theme.typo.ui_sm_size))
        .cursor_pointer()
        .hover(|s| s.bg(theme.hover))
        .active(|s| s.bg(theme.active))
        .child(div().min_w(px(0.)).truncate().child(label))
}

fn render_subpage_header(
    theme: &GpuiTheme,
    page: InspectorPage,
    return_page: Option<InspectorPage>,
    subtitle: Option<String>,
    back_fh: &gpui::FocusHandle,
    cx: &mut Context<WorkbenchShell>,
) -> gpui::Stateful<gpui::Div> {
    let back_target = return_page
        .filter(|p| p.is_permanent())
        .unwrap_or(InspectorPage::Library);
    let back_label = format!("‹ 返回{}", back_target.label());
    div()
        .id("right-panel-subpage-header")
        .min_h(px(36.))
        .px(px(12.))
        .py(px(6.))
        .flex_shrink_0()
        .bg(theme.panel)
        .border_b_1()
        .border_color(theme.line)
        .flex()
        .items_center()
        .gap(px(8.))
        .child(crate::theme::with_neutral_focus(
            div()
                .id("btn-inspector-subpage-back")
                .h(px(28.))
                .px(px(8.))
                .flex_shrink_0()
                .rounded(theme.r_control)
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover).text_color(theme.text))
                .active(|s| s.bg(theme.active))
                .flex()
                .items_center()
                .text_size(theme.fonts.caption())
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.text_muted)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.return_from_inspector_subpage(window, cx);
                }))
                .child(back_label),
            back_fh,
            theme,
        ))
        .child(div().w(px(1.)).h(px(14.)).bg(theme.line).flex_shrink_0())
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .child(
                    div()
                        .truncate()
                        .text_size(theme.fonts.caption())
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child(page.label()),
                )
                .when_some(subtitle, |col, sub| {
                    col.child(
                        div()
                            .truncate()
                            .text_size(theme.fonts.meta())
                            .text_color(theme.text_muted)
                            .child(sub),
                    )
                }),
        )
        .child(
            div()
                .id("btn-close-right-panel")
                .w(px(28.))
                .h(px(28.))
                .flex_shrink_0()
                .rounded(theme.r_control)
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .active(|s| s.bg(theme.active))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _, window, cx| this.close_right_panel(window, cx)))
                .child(
                    svg()
                        .path(IconName::PanelRightClose.path())
                        .size(px(15.))
                        .text_color(theme.text_muted),
                ),
        )
}

fn card(theme: &GpuiTheme) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .flex_shrink_0()
        .gap(px(10.))
        .p(px(14.))
        .rounded(px(12.))
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line_strong)
        .shadow(theme.sh_floating.clone())
}

fn scroll(id: impl Into<SharedString>) -> gpui::Stateful<gpui::Div> {
    let id: SharedString = id.into();
    div()
        .id(id)
        .flex_1()
        .min_h(px(0.))
        .overflow_y_scroll()
        .px(px(16.))
        .py(px(14.))
        .flex()
        .flex_col()
        .gap(px(12.))
}

// Slot 2 belongs to the overlay shell or the docked decision bar, never both.
fn drawer_glass<T: Styled>(el: T, theme: &GpuiTheme) -> T {
    let tint = match theme.mode {
        ThemeMode::Dark => gpui::Hsla::from(gpui::rgb(0x18191e)).opacity(0.84),
        ThemeMode::Light => gpui::Hsla::from(gpui::rgb(0xfcfbf8)).opacity(0.86),
    };
    el.backdrop_blur(px(16.)).bg(tint)
}

pub fn render_right_panel(
    theme: &GpuiTheme,
    props: RightPanelRenderProps<'_>,
    window: &mut Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let store = props.store;
    let remote = store.active_remote_thread();
    let library_entity = props.files.library.clone();
    let lightbox_entity = props.files.lightbox.clone();

    let mut panel = div()
        .when(props.metrics.right_panel_is_drawer, |drawer| {
            // Keep the host's occlusion and shadow, but let the filter see the transcript.
            drawer.on_children_prepainted(|_, window, _| {
                window.expose_backdrop_through("responsive-right-drawer-host");
            })
        })
        .id("workbench-right-panel")
        .size_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .border_l_1()
        .border_color(theme.line)
        .bg(theme.panel)
        .text_size(px(theme.typo.ui_sm_size))
        .line_height(px(20.))
        .when(props.metrics.right_panel_is_drawer, |el| {
            drawer_glass(el, theme)
        })
        .child(lightbox_entity);

    // Unified single-writer routing on `props.inspector_page` (`005` / E1).
    let back_fh = props.focus_rings.handle("btn-inspector-subpage-back", cx);
    match props.inspector_page {
        InspectorPage::Pending => {
            if props.files.panel.selected.is_none() {
                return panel
                    .child(render_subpage_header(
                        theme,
                        InspectorPage::Pending,
                        props.return_page,
                        None,
                        &back_fh,
                        cx,
                    ))
                    .child(crate::sidebar::render_pending_panel(
                        theme, store, true, cx,
                    ));
            }
            return panel.child(pending(theme, &props, cx));
        }
        InspectorPage::Changes => {
            return panel
                .child(render_subpage_header(
                    theme,
                    InspectorPage::Changes,
                    props.return_page,
                    None,
                    &back_fh,
                    cx,
                ))
                .child(render_changes_page(theme, &props, window, cx));
        }
        InspectorPage::Family => {
            return panel
                .child(render_subpage_header(
                    theme,
                    InspectorPage::Family,
                    props.return_page,
                    None,
                    &back_fh,
                    cx,
                ))
                .child(render_family_page(theme, &props, cx));
        }
        InspectorPage::Background => {
            return panel
                .child(render_subpage_header(
                    theme,
                    InspectorPage::Background,
                    props.return_page,
                    None,
                    &back_fh,
                    cx,
                ))
                .child(render_background_page(theme, &props, cx));
        }
        InspectorPage::Library | InspectorPage::Context => {}
    }

    let pending_list = requests(store);

    // 1. Clean 2-tab permanent header bar (`文件库` | `上下文` + collapse button)
    panel = panel.child(render_permanent_tab_bar(
        theme,
        props.inspector_page,
        &library_entity,
        props.focus_rings,
        cx,
    ));

    // 2. Non-intrusive 1-line approval strip ONLY when pending approvals exist (0px otherwise).
    if let Some(first_req) = pending_list.first().cloned() {
        let pending_count = pending_list.len();
        let sig = theme.signal(SignalPriority::Pending);
        panel = panel.child(
            div()
                .id("right-panel-pending-inline-strip")
                .flex_shrink_0()
                .px(px(14.))
                .py(px(7.))
                .bg(sig.bg)
                .border_b_1()
                .border_color(sig.border)
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_pending_request(first_req.clone(), window, cx);
                }))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .min_w(px(0.))
                        .child(
                            svg()
                                .path(IconName::ShieldCheck.path())
                                .size(px(14.))
                                .flex_shrink_0()
                                .text_color(sig.ink),
                        )
                        .child(
                            div()
                                .text_size(theme.fonts.meta())
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(sig.ink)
                                .truncate()
                                .child(format!("{pending_count} 项待处理交互")),
                        ),
                )
                .child(
                    div()
                        .text_size(theme.fonts.meta())
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(sig.ink)
                        .flex_shrink_0()
                        .child("处理 ↗"),
                ),
        );
    }

    // 3. Body: strictly `Library` ("文件库") or `Context` ("上下文").
    match props.inspector_page {
        InspectorPage::Library => {
            let ws = store.active_thread_workspace().filter(|_| remote.is_none());
            panel = panel.child(
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(render_library_tab(
                        theme,
                        LibraryTabRenderProps {
                            store,
                            is_remote: remote.is_some(),
                            remote_host_label: remote.map(|r| r.host_display_name.as_str()),
                            workspace_path: ws.map(|w| w.path.as_str()),
                            panel_width: props.metrics.right_panel_width,
                            files: props.files,
                            library_search_input: props.library_search_input,
                            shell: props.shell.clone(),
                        },
                        cx,
                    )),
            );
        }
        InspectorPage::Context => {
            panel = panel.child(render_context_tab(
                theme,
                store,
                props.confirmed_slash,
                &library_entity,
                props.copied_key,
                props.focus_rings,
                cx,
            ));
        }
        _ => {}
    }

    panel
}

fn render_permanent_tab_bar(
    theme: &GpuiTheme,
    active_page: InspectorPage,
    library_entity: &Entity<files::LibraryPanelState>,
    focus_rings: &crate::theme::FocusRingRegistry,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    div()
        .id("right-panel-v7-tabs")
        .h(px(48.))
        .px(px(12.))
        .flex_shrink_0()
        .bg(theme.panel)
        .border_b_1()
        .border_color(theme.line)
        .flex()
        .items_center()
        .gap(px(6.))
        .children(InspectorPage::PERMANENT.into_iter().enumerate().map(|(ix, page)| {
            let is_active = page == active_page;
            let icon = match page {
                InspectorPage::Library => IconName::Folder,
                _ => IconName::Layers,
            };
            let lib_click = library_entity.clone();
            let fh = focus_rings.handle(&format!("btn-right-v7-tab-{ix}"), cx);
            let tab_el = div()
                .id(("btn-right-v7-tab", ix))
                .relative()
                .flex_1()
                .min_w(px(0.))
                .h(px(34.))
                .px(px(10.))
                .rounded(theme.r_control)
                .bg(if is_active {
                    theme.raised
                } else {
                    theme.panel.opacity(0.0)
                })
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover).text_color(theme.text))
                .active(|s| s.bg(theme.active))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(7.))
                .on_click(cx.listener(move |this, _, window, cx| {
                    lib_click.update(cx, |lib, cx| {
                        lib.html_detail_key = None;
                        cx.notify();
                    });
                    this.select_inspector_page(page, window, cx);
                }))
                .child(
                    svg()
                        .path(icon.path())
                        .size(px(15.))
                        .flex_shrink_0()
                        .text_color(if is_active {
                            theme.brand
                        } else {
                            theme.text_muted
                        }),
                )
                .child(
                    div()
                        .text_size(theme.fonts.caption())
                        .font_weight(if is_active {
                            gpui::FontWeight::SEMIBOLD
                        } else {
                            gpui::FontWeight::NORMAL
                        })
                        .text_color(if is_active {
                            theme.text
                        } else {
                            theme.text_muted
                        })
                        .truncate()
                        .child(page.label()),
                )
                .when(is_active, |el| {
                    el.child(
                        div()
                            .absolute()
                            .bottom(px(0.))
                            .left(px(12.))
                            .right(px(12.))
                            .h(px(2.))
                            .rounded_full()
                            .bg(theme.brand),
                    )
                });
            crate::theme::with_neutral_focus(tab_el, &fh, theme)
        }))
        .child(
            div()
                .id("btn-close-right-panel")
                .w(px(29.))
                .h(px(29.))
                .flex_shrink_0()
                .rounded(px(6.))
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .active(|s| s.bg(theme.active))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _, window, cx| this.close_right_panel(window, cx)))
                .child(
                    svg()
                        .path(IconName::PanelRightClose.path())
                        .size(px(16.))
                        .text_color(theme.text_muted),
                ),
        )
}

// ============================================================================
// E2: Changes Subpage (`会话已确认 N` | `工作区 Git`) + Foreground Read-Mark Gate
// ============================================================================

fn render_changes_page(
    theme: &GpuiTheme,
    props: &RightPanelRenderProps<'_>,
    window: &mut Window,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let store = props.store;
    let is_remote = store.active_remote_thread().is_some();
    let active_thread = store.active_display_thread();
    let confirmed_files = active_thread
        .map(|t| t.confirmed_file_changes())
        .unwrap_or_default();
    let confirmed_len = confirmed_files.len();
    let source = if is_remote {
        ChangeSource::Confirmed
    } else {
        props.files.panel.change_source
    };

    // Foreground post-paint read-mark gate (`005` / E2):
    // Only mark changes read after confirmed changes are actually painted in foreground
    // with no upper blocking overlay, never on Git view or remote threads.
    if !is_remote
        && source == ChangeSource::Confirmed
        && !props.has_blocking_overlay
        && window.is_window_active()
        && let Some(thread) = active_thread
        && thread.has_unread_changes
    {
        let tid = thread.id.clone();
        let rev = props.files.panel.changes_revision;
        if props.files.panel.presented_changes.as_ref() != Some(&(tid.clone(), rev)) {
            let weak = props.shell.clone();
            window.on_next_frame(move |window, cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.maybe_mark_changes_read_after_paint(&tid, rev, window, cx);
                });
            });
        }
    }

    let segmented = div()
        .id("changes-source-segmented")
        .h(px(36.))
        .px(px(12.))
        .flex_shrink_0()
        .border_b_1()
        .border_color(theme.line)
        .flex()
        .items_center()
        .gap(px(6.))
        .child(
            div()
                .id("btn-changes-source-confirmed")
                .flex_1()
                .h(px(28.))
                .px(px(8.))
                .rounded(theme.r_control)
                .cursor_pointer()
                .bg(if source == ChangeSource::Confirmed {
                    theme.raised
                } else {
                    theme.panel.opacity(0.0)
                })
                .border_1()
                .border_color(if source == ChangeSource::Confirmed {
                    theme.line_strong
                } else {
                    theme.panel.opacity(0.0)
                })
                .hover(|s| s.bg(theme.hover))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(5.))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.set_change_source(ChangeSource::Confirmed, window, cx);
                }))
                .child(
                    div()
                        .text_size(theme.fonts.caption())
                        .font_weight(if source == ChangeSource::Confirmed {
                            gpui::FontWeight::SEMIBOLD
                        } else {
                            gpui::FontWeight::NORMAL
                        })
                        .text_color(if source == ChangeSource::Confirmed {
                            theme.text
                        } else {
                            theme.text_muted
                        })
                        .child(format!("会话已确认 {confirmed_len}")),
                ),
        )
        .child(
            div()
                .id("btn-changes-source-git")
                .flex_1()
                .h(px(28.))
                .px(px(8.))
                .rounded(theme.r_control)
                .when(!is_remote, |el| {
                    el.cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.set_change_source(ChangeSource::Git, window, cx);
                        }))
                })
                .bg(if source == ChangeSource::Git {
                    theme.raised
                } else {
                    theme.panel.opacity(0.0)
                })
                .border_1()
                .border_color(if source == ChangeSource::Git {
                    theme.line_strong
                } else {
                    theme.panel.opacity(0.0)
                })
                .flex()
                .items_center()
                .justify_center()
                .gap(px(5.))
                .child(
                    div()
                        .text_size(theme.fonts.caption())
                        .font_weight(if source == ChangeSource::Git {
                            gpui::FontWeight::SEMIBOLD
                        } else {
                            gpui::FontWeight::NORMAL
                        })
                        .text_color(if is_remote {
                            theme.text_faint
                        } else if source == ChangeSource::Git {
                            theme.text
                        } else {
                            theme.text_muted
                        })
                        .child(if is_remote {
                            "远端不读本地 Git"
                        } else {
                            "工作区 Git"
                        }),
                ),
        );

    let body = match source {
        ChangeSource::Confirmed => {
            let mut list = scroll("changes-confirmed-scroll");
            if let Some(focus_path) = props.files.panel.focus_change_path.as_deref()
                && !confirmed_files.iter().any(|f| f.path == focus_path)
            {
                list = list.child(
                    div()
                        .px(px(10.))
                        .py(px(8.))
                        .rounded(theme.r_md)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .text_size(theme.fonts.caption())
                        .text_color(theme.text_muted)
                        .child(format!("该文件不在本次已确认改动中：{focus_path}")),
                );
            }
            if confirmed_files.is_empty() {
                list = list.child(
                    div()
                        .py(px(20.))
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(theme.fonts.caption())
                                .text_color(theme.text_muted)
                                .child("当前会话暂无已确认改动"),
                        )
                        .when(!is_remote, |col| {
                            col.child(
                                action(theme, "btn-empty-confirmed-to-git", "查看工作区 Git 状态")
                                    .bg(theme.raised)
                                    .border_1()
                                    .border_color(theme.line)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.set_change_source(ChangeSource::Git, window, cx);
                                    })),
                            )
                        }),
                );
            } else {
                let scope_tid = active_thread
                    .map(|t| t.id.as_str())
                    .unwrap_or("draft");
                for (ix, file) in confirmed_files.iter().enumerate() {
                    let path_key = file.path.clone();
                    let collapsed = props.collapsed_diff_files.contains(&path_key);
                    let full_key = crate::layout::diff_full_expand_key(
                        &format!("confirmed:{scope_tid}"),
                        &file.path,
                    );
                    let full_expanded = props.collapsed_diff_files.contains(&full_key);
                    let toggle_path = path_key.clone();
                    let toggle_full = full_key.clone();
                    let shell_toggle = props.shell.clone();
                    let shell_full = props.shell.clone();
                    let is_focused = props
                        .files
                        .panel
                        .focus_change_path
                        .as_deref()
                        == Some(file.path.as_str());
                    list = list.child(
                        div()
                            .when(is_focused, |w| {
                                w.rounded(theme.r_md)
                                    .border_1()
                                    .border_color(theme.brand)
                            })
                            .child(render_unified_diff_file(
                                theme,
                                format!("confirmed-change-{ix}").into(),
                                file,
                                collapsed,
                                Some((shell_toggle, toggle_path)),
                                true,
                                full_expanded,
                                Some((shell_full, toggle_full)),
                            )),
                    );
                }
            }
            list.into_any_element()
        }
        ChangeSource::Git => {
            let mut list = scroll("changes-git-scroll");
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(theme.fonts.meta())
                            .text_color(theme.text_muted)
                            .truncate()
                            .child(
                                props
                                    .files
                                    .panel
                                    .dir
                                    .as_deref()
                                    .unwrap_or("未绑定本地目录")
                                    .to_string(),
                            ),
                    )
                    .child(
                        action(theme, "btn-git-refresh", "刷新")
                            .bg(theme.raised)
                            .border_1()
                            .border_color(theme.line)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh_git_current(cx);
                            })),
                    ),
            );
            match &props.files.panel.snapshot {
                None => {
                    if props.files.panel.dir.is_none() {
                        list = list.child(
                            div()
                                .py(px(16.))
                                .text_size(theme.fonts.caption())
                                .text_color(theme.text_muted)
                                .child("当前未绑定本地工作区目录"),
                        );
                    } else {
                        list = list.child(
                            div()
                                .py(px(16.))
                                .text_size(theme.fonts.caption())
                                .text_color(theme.text_muted)
                                .child("正在读取工作区 Git 状态…"),
                        );
                    }
                }
                Some(Err(err)) => {
                    let not_repo = err.to_ascii_lowercase().contains("not a git repository");
                    list = list.child(
                        card(theme)
                            .child(
                                div()
                                    .text_size(theme.fonts.caption())
                                    .text_color(theme.text)
                                    .child(if not_repo {
                                        "此目录不是 Git 仓库".to_string()
                                    } else {
                                        format!("读取 Git 失败：{err}")
                                    }),
                            )
                            .child(
                                action(theme, "btn-git-err-to-confirmed", "看会话改动")
                                    .bg(theme.inset)
                                    .border_1()
                                    .border_color(theme.line)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.set_change_source(ChangeSource::Confirmed, window, cx);
                                    })),
                            ),
                    );
                }
                Some(Ok(snapshot)) => {
                    if snapshot.rows.is_empty() {
                        list = list.child(
                            div()
                                .py(px(16.))
                                .text_size(theme.fonts.caption())
                                .text_color(theme.text_muted)
                                .child("工作区干净，暂无未提交改动"),
                        );
                    } else {
                        for group in files::GitGroup::ALL {
                            let group_rows: Vec<&GitRow> = snapshot
                                .rows
                                .iter()
                                .filter(|r| r.group == group)
                                .collect();
                            if group_rows.is_empty() {
                                continue;
                            }
                            list = list.child(
                                div()
                                    .text_size(theme.fonts.meta())
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.text_muted)
                                    .child(format!("{} ({})", group.label(), group_rows.len())),
                            );
                            for (ix, row) in group_rows.into_iter().enumerate() {
                                let is_sel = props.files.panel.row.as_ref() == Some(row);
                                let click_row = row.clone();
                                let row_path = row.path.clone();
                                list = list.child(
                                    div()
                                        .id(("git-row", (group as usize) * 1000 + ix))
                                        .h(px(32.))
                                        .px(px(8.))
                                        .rounded(theme.r_control)
                                        .bg(if is_sel { theme.raised } else { theme.panel })
                                        .border_1()
                                        .border_color(if is_sel {
                                            theme.brand
                                        } else {
                                            theme.line
                                        })
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .flex()
                                        .items_center()
                                        .gap(px(8.))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.refresh_git(Some(click_row.clone()), cx);
                                        }))
                                        .child(
                                            div()
                                                .w(px(18.))
                                                .flex_shrink_0()
                                                .font(theme.fonts.mono_font.clone())
                                                .text_size(theme.fonts.meta())
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(theme.brand)
                                                .child(row.status.to_string()),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w(px(0.))
                                                .truncate()
                                                .text_size(theme.fonts.caption())
                                                .text_color(theme.text)
                                                .child(row_path),
                                        ),
                                );
                            }
                        }
                        if let Some(patch_res) = &snapshot.patch {
                            match patch_res {
                                Ok(diff_file) => {
                                    let full_key = crate::layout::diff_full_expand_key(
                                        "git-patch",
                                        &diff_file.path,
                                    );
                                    let full_expanded =
                                        props.collapsed_diff_files.contains(&full_key);
                                    let selected_group = props
                                        .files
                                        .panel
                                        .row
                                        .as_ref()
                                        .map(|r| r.group)
                                        .unwrap_or(files::GitGroup::Unstaged);
                                    list = list.child(render_git_diff_with_annotations(
                                        theme,
                                        props,
                                        &snapshot.root,
                                        &snapshot.base,
                                        selected_group,
                                        diff_file,
                                        full_expanded,
                                        full_key,
                                        cx,
                                    ));
                                }
                                Err(err) => {
                                    list = list.child(
                                        div()
                                            .p(px(10.))
                                            .rounded(theme.r_md)
                                            .bg(theme.inset)
                                            .text_size(theme.fonts.caption())
                                            .text_color(theme.text_muted)
                                            .child(err.clone()),
                                    );
                                }
                            }
                        }
                    }
                }
            }
            list.into_any_element()
        }
    };

    div()
        .size_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(segmented)
        .child(body)
        .into_any_element()
}

/// Interactive Git Diff patch view with inline row-click annotation, save/cancel editor,
/// and stale-anchor rebind/remove controls (`005` / C5).
#[allow(clippy::too_many_arguments)]
fn render_git_diff_with_annotations(
    theme: &GpuiTheme,
    props: &RightPanelRenderProps<'_>,
    root: &str,
    base: &str,
    group: files::GitGroup,
    file: &workbench_core::model::UnifiedDiffFile,
    show_all_lines: bool,
    full_key: String,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let store = props.store;
    let is_remote = store.active_remote_thread().is_some();
    let is_archived = store.is_viewing_archived_thread();
    let active_tid = store.active_thread_id.as_deref();
    let can_annotate = !is_remote && !is_archived && active_tid.is_some();

    let added_bg = match theme.mode {
        ThemeMode::Light => theme.good.opacity(0.11),
        ThemeMode::Dark => theme.good.opacity(0.16),
    };
    let removed_bg = match theme.mode {
        ThemeMode::Light => theme.bad.opacity(0.11),
        ThemeMode::Dark => theme.bad.opacity(0.16),
    };

    let plan = crate::cards::plan_diff_render_lines(
        file,
        (!show_all_lines).then_some(crate::cards::DEFAULT_DIFF_MAX_RENDER_LINES),
    );

    // Collect existing diff annotations belonging to this file in the active local thread.
    let file_annotations: Vec<(
        String,
        crate::thread::annotations::DiffAnchor,
        String,
        Option<crate::thread::annotations::DiffAnchor>,
    )> = active_tid
        .filter(|_| !is_remote)
        .map(|tid| {
            store
                .draft_annotations_for(Some(tid))
                .iter()
                .filter_map(|ann| {
                    let anchor = crate::thread::annotations::DiffAnchor::decode(ann)?;
                    if anchor.thread == tid && anchor.root == root && anchor.path == file.path {
                        let rebind_target = props
                            .files
                            .panel
                            .current_lines
                            .get(&ann.id)
                            .and_then(Option::as_ref)
                            .cloned();
                        Some((ann.id.clone(), anchor, ann.note.clone(), rebind_target))
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    let active_editor = active_tid
        .and_then(|tid| props.files.panel.editors.get(tid))
        .filter(|(anchor, _)| anchor.root == root && anchor.path == file.path);

    let mut wrapper = div()
        .id("git-selected-patch-wrap")
        .w_full()
        .flex()
        .flex_col()
        .gap(px(8.));

    // 1. Existing Diff annotations (with stale rebind & remove actions)
    if !file_annotations.is_empty() {
        let mut ann_list = div()
            .id("git-diff-annotations-list")
            .w_full()
            .flex()
            .flex_col()
            .gap(px(6.));
        for (ix, (ann_id, anchor, note, rebind_target)) in file_annotations.into_iter().enumerate()
        {
            let tid_for_remove = anchor.thread.clone();
            let id_for_remove = ann_id.clone();
            let id_for_rebind = ann_id.clone();
            let is_stale = anchor.stale;
            let sig = theme.signal(if is_stale {
                SignalPriority::Error
            } else {
                SignalPriority::Pending
            });
            ann_list = ann_list.child(
                div()
                    .id(("git-diff-ann-card", ix))
                    .w_full()
                    .p(px(8.))
                    .rounded(theme.r_control)
                    .bg(theme.raised)
                    .border_1()
                    .border_color(if is_stale { sig.border } else { theme.line })
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(6.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .truncate()
                                    .font(theme.fonts.mono_font.clone())
                                    .text_size(theme.fonts.meta())
                                    .text_color(if is_stale { sig.ink } else { theme.text_muted })
                                    .child(if is_stale {
                                        format!("已过期 · {}", anchor.label())
                                    } else {
                                        anchor.label()
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(4.))
                                    .when_some(rebind_target.filter(|_| is_stale), |row, next| {
                                        let id_rb = id_for_rebind.clone();
                                        row.child(
                                            div()
                                                .id(("btn-rebind-diff-ann", ix))
                                                .h(px(22.))
                                                .px(px(6.))
                                                .rounded(theme.r_chip)
                                                .bg(theme.brand.opacity(0.14))
                                                .text_size(theme.fonts.meta())
                                                .text_color(theme.brand)
                                                .cursor_pointer()
                                                .hover(|s| s.bg(theme.brand.opacity(0.22)))
                                                .flex()
                                                .items_center()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.rebind_diff(&id_rb, &next, cx);
                                                }))
                                                .child("重新绑定"),
                                        )
                                    })
                                    .child(
                                        div()
                                            .id(("btn-remove-diff-ann", ix))
                                            .h(px(22.))
                                            .px(px(6.))
                                            .rounded(theme.r_chip)
                                            .text_size(theme.fonts.meta())
                                            .text_color(theme.text_muted)
                                            .cursor_pointer()
                                            .hover(|s| s.bg(theme.hover).text_color(theme.text))
                                            .flex()
                                            .items_center()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.remove_diff(
                                                    &tid_for_remove,
                                                    &id_for_remove,
                                                    cx,
                                                );
                                            }))
                                            .child("移除"),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .text_size(theme.fonts.caption())
                            .text_color(theme.text)
                            .child(note),
                    ),
            );
        }
        wrapper = wrapper.child(ann_list);
    }

    // 2. Active inline Diff annotation editor (`finish_diff(true)` / `finish_diff(false)`)
    if let Some((editing_anchor, editor_state)) = active_editor {
        wrapper = wrapper.child(
            div()
                .id("git-diff-inline-editor")
                .w_full()
                .p(px(10.))
                .rounded(theme.r_control)
                .bg(theme.raised)
                .border_1()
                .border_color(theme.brand.opacity(0.45))
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .text_size(theme.fonts.meta())
                        .text_color(theme.text_muted)
                        .truncate()
                        .child(format!("批注 {}", editing_anchor.label())),
                )
                .child(
                    div()
                        .w_full()
                        .min_h(px(64.))
                        .max_h(px(120.))
                        .rounded(theme.r_control)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .px(px(6.))
                        .py(px(4.))
                        .child(
                            gpui_component::input::Textarea::new(editor_state)
                                .appearance(false)
                                .bordered(false)
                                .text_size(theme.fonts.caption())
                                .text_color(theme.text),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(6.))
                        .child(
                            div()
                                .id("btn-cancel-diff-ann")
                                .h(px(26.))
                                .px(px(10.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .flex()
                                .items_center()
                                .text_size(theme.fonts.caption())
                                .text_color(theme.text_muted)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.finish_diff(false, cx);
                                }))
                                .child("取消"),
                        )
                        .child(
                            div()
                                .id("btn-save-diff-ann")
                                .h(px(26.))
                                .px(px(10.))
                                .rounded(theme.r_control)
                                .bg(theme.brand)
                                .cursor_pointer()
                                .hover(|s| s.opacity(0.92))
                                .flex()
                                .items_center()
                                .text_size(theme.fonts.caption())
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.brand_fg)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.finish_diff(true, cx);
                                }))
                                .child("保存批注"),
                        ),
                ),
        );
    }

    // 3. Diff patch card where each line is clickable to add a DiffAnchor annotation (`edit_diff`).
    let mut card = div()
        .id("git-selected-patch")
        .w_full()
        .rounded(theme.r_control)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(
            div()
                .h(px(32.))
                .px(px(10.))
                .bg(theme.raised)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .font(theme.fonts.mono_font.clone())
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .truncate()
                        .child(file.path.clone()),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .when(can_annotate, |row| {
                            row.child(
                                div()
                                    .text_size(theme.fonts.meta())
                                    .text_color(theme.text_faint)
                                    .child("点击行添加批注"),
                            )
                        })
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .font_features(theme.tabular_nums())
                                .text_size(theme.fonts.meta())
                                .text_color(theme.good_ink)
                                .child(format!("+{}", file.additions)),
                        )
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .font_features(theme.tabular_nums())
                                .text_size(theme.fonts.meta())
                                .text_color(theme.bad)
                                .child(format!("-{}", file.deletions)),
                        ),
                ),
        );

    let mut lines_box = div()
        .w_full()
        .border_t_1()
        .border_color(theme.line)
        .bg(theme.inset)
        .font(theme.fonts.mono_font.clone())
        .text_size(px(theme.typo.caption_size))
        .line_height(px(theme.typo.caption_line_height))
        .flex()
        .flex_col();

    let mut global_row_ix = 0usize;
    for (vis_ix, (hunk_ix, line_limit)) in plan.visible_hunks.into_iter().enumerate() {
        let hunk = &file.hunks[hunk_ix];
        let mut hunk_el = div()
            .w_full()
            .flex()
            .flex_col()
            .when(vis_ix > 0, |el| el.border_t_1().border_color(theme.line))
            .child(
                div()
                    .px(px(10.))
                    .py(px(3.))
                    .bg(theme.raised.opacity(0.65))
                    .text_size(px(theme.typo.caption_size))
                    .text_color(theme.text_faint)
                    .truncate()
                    .child(hunk.header.clone()),
            );

        for line in hunk.lines.iter().take(line_limit) {
            let row_ix = global_row_ix;
            global_row_ix += 1;
            let (row_bg, marker, marker_color, text_color) = match line.kind {
                workbench_core::model::DiffLineKind::Added => {
                    (Some(added_bg), "+", theme.good_ink, theme.text)
                }
                workbench_core::model::DiffLineKind::Removed => {
                    (Some(removed_bg), "-", theme.bad, theme.text)
                }
                workbench_core::model::DiffLineKind::Context => {
                    (None, " ", theme.text_ghost, theme.text_muted)
                }
            };
            let (is_old, num_opt) = match line.kind {
                workbench_core::model::DiffLineKind::Removed => (true, line.old_line),
                workbench_core::model::DiffLineKind::Added
                | workbench_core::model::DiffLineKind::Context => {
                    if line.new_line.is_some() {
                        (false, line.new_line)
                    } else {
                        (true, line.old_line)
                    }
                }
            };
            let line_no_str = num_opt
                .map(|n| format!("{n:>4}"))
                .unwrap_or_else(|| "    ".to_string());
            let code_text = if line.content.is_empty() {
                " ".to_string()
            } else {
                line.content.clone()
            };
            let click_anchor = if can_annotate {
                active_tid.zip(num_opt).map(|(tid, number)| {
                    crate::thread::annotations::DiffAnchor {
                        thread: tid.to_string(),
                        root: root.to_string(),
                        path: file.path.clone(),
                        base: base.to_string(),
                        group,
                        old: is_old,
                        number,
                        original: line.content.clone(),
                        stale: false,
                    }
                })
            } else {
                None
            };
            let row_el = div()
                .id(("git-diff-line", row_ix))
                .w_full()
                .px(px(8.))
                .py(px(1.))
                .when_some(row_bg, |r, bg| r.bg(bg))
                .when_some(click_anchor, |r, anchor| {
                    r.cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.edit_diff(anchor.clone(), window, cx);
                        }))
                })
                .flex()
                .items_start()
                .gap(px(6.))
                .child(
                    div()
                        .w(px(34.))
                        .flex_shrink_0()
                        .font_features(theme.tabular_nums())
                        .text_color(theme.text_ghost)
                        .child(line_no_str),
                )
                .child(
                    div()
                        .w(px(10.))
                        .flex_shrink_0()
                        .text_color(marker_color)
                        .child(marker),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_color(text_color)
                        .child(code_text),
                );
            hunk_el = hunk_el.child(row_el);
        }
        lines_box = lines_box.child(hunk_el);
    }

    card = card.child(lines_box);

    if plan.omitted_lines > 0 || (show_all_lines && plan.total_lines > crate::cards::DEFAULT_DIFF_MAX_RENDER_LINES) {
        let toggle_key = full_key;
        let btn_label = if plan.omitted_lines > 0 {
            format!("显示全部 {} 行", plan.total_lines)
        } else {
            format!("收起至前 {} 行", crate::cards::DEFAULT_DIFF_MAX_RENDER_LINES)
        };
        card = card.child(
            div()
                .w_full()
                .px(px(10.))
                .py(px(6.))
                .border_t_1()
                .border_color(theme.line)
                .bg(theme.raised.opacity(0.75))
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(theme.fonts.meta())
                        .text_color(theme.text_muted)
                        .child(format!("共 {} 行", plan.total_lines)),
                )
                .child(
                    div()
                        .id("btn-git-diff-expand-all")
                        .px(px(8.))
                        .py(px(3.))
                        .rounded(theme.r_control)
                        .bg(theme.panel)
                        .border_1()
                        .border_color(theme.line_strong)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .text_size(theme.fonts.meta())
                        .text_color(theme.text)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_diff_file_full_expand(toggle_key.clone(), cx);
                        }))
                        .child(btn_label),
                ),
        );
    }

    wrapper.child(card).into_any_element()
}

// ============================================================================
// E3: Family (Parent / Child Comparison) & Background Tasks Subpages
// ============================================================================

fn render_family_page(
    theme: &GpuiTheme,
    props: &RightPanelRenderProps<'_>,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let store = props.store;
    // Remote host family view (002 alignment: read-only jump, zero local swap/SQLite fetch).
    if let Some(remote) = store.active_remote_thread() {
        let ctx = build_session_context(store);
        let host_id = remote.host_id.clone();
        let ws_id = remote.shared_workspace_id.clone();
        let mut body = scroll("family-remote-scroll");
        if ctx.parent_thread.is_none() && ctx.child_threads.is_empty() {
            body = body.child(
                div()
                    .py(px(20.))
                    .text_size(theme.fonts.caption())
                    .text_color(theme.text_muted)
                    .child("当前未载入关联会话"),
            );
            return body.into_any_element();
        }
        if let Some(parent) = ctx.parent_thread {
            let h = host_id.clone();
            let w = ws_id.clone();
            let tid = parent.thread_id.clone();
            body = body.child(
                card(theme)
                    .child(
                        div()
                            .text_size(theme.fonts.meta())
                            .text_color(theme.text_faint)
                            .child("父会话（远端）"),
                    )
                    .child(
                        div()
                            .text_size(theme.fonts.caption())
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child(parent.title),
                    )
                    .when(parent.clickable, |c| {
                        c.child(
                            action(theme, "btn-open-remote-parent", "在主区打开")
                                .bg(theme.inset)
                                .border_1()
                                .border_color(theme.line)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_remote_thread(
                                        h.clone(),
                                        tid.clone(),
                                        Some(w.clone()),
                                        window,
                                        cx,
                                    );
                                })),
                        )
                    }),
            );
        }
        for (ix, child) in ctx.child_threads.into_iter().enumerate() {
            let h = host_id.clone();
            let w = ws_id.clone();
            let tid = child.thread_id.clone();
            body = body.child(
                card(theme)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(6.))
                            .child(
                                div()
                                    .text_size(theme.fonts.meta())
                                    .text_color(theme.text_faint)
                                    .child(format!("子会话 #{}", ix + 1)),
                            )
                            .child(
                                div()
                                    .text_size(theme.fonts.meta())
                                    .text_color(theme.text_muted)
                                    .child(child.status_label),
                            ),
                    )
                    .child(
                        div()
                            .text_size(theme.fonts.caption())
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child(child.title),
                    )
                    .child(
                        action(theme, format!("btn-open-remote-child-{ix}"), "在主区打开")
                            .bg(theme.inset)
                            .border_1()
                            .border_color(theme.line)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_remote_thread(
                                    h.clone(),
                                    tid.clone(),
                                    Some(w.clone()),
                                    window,
                                    cx,
                                );
                            })),
                    ),
            );
        }
        return body.into_any_element();
    }

    let options = children(store);
    let Some(main_thread) = store.active_thread() else {
        return scroll("family-empty-scroll")
            .child(
                div()
                    .py(px(20.))
                    .text_size(theme.fonts.caption())
                    .text_color(theme.text_muted)
                    .child("当前未载入关联会话"),
            )
            .into_any_element();
    };
    if options.is_empty() {
        return scroll("family-empty-scroll")
            .child(
                div()
                    .py(px(20.))
                    .text_size(theme.fonts.caption())
                    .text_color(theme.text_muted)
                    .child("当前未载入关联会话"),
            )
            .into_any_element();
    }

    let state = &props.files.panel;
    let selected = state
        .child
        .as_deref()
        .and_then(|id| options.iter().copied().find(|t| t.id == id))
        .or_else(|| options.first().copied());

    let selector_bar = div()
        .id("family-selector-bar")
        .min_h(px(36.))
        .px(px(12.))
        .py(px(6.))
        .flex_shrink_0()
        .border_b_1()
        .border_color(theme.line)
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(6.))
        .children(options.iter().enumerate().map(|(ix, rel)| {
            let is_parent = main_thread.parent_thread_id.as_deref() == Some(rel.id.as_str());
            let role = if is_parent { "父会话" } else { "子会话" };
            let is_sel = selected.is_some_and(|s| s.id == rel.id);
            let rel_id = rel.id.clone();
            let pending_cnt = rel.pending_interactions.len();
            let label = if pending_cnt > 0 {
                format!("{role} · {} ({pending_cnt})", rel.title)
            } else {
                format!("{role} · {}", rel.title)
            };
            div()
                .id(("btn-family-select", ix))
                .h(px(28.))
                .max_w(px(220.))
                .px(px(8.))
                .rounded(theme.r_control)
                .bg(if is_sel { theme.raised } else { theme.inset })
                .border_1()
                .border_color(if is_sel { theme.brand } else { theme.line })
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .flex()
                .items_center()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.choose_child(rel_id.clone(), cx);
                }))
                .child(
                    div()
                        .truncate()
                        .text_size(theme.fonts.meta())
                        .font_weight(if is_sel {
                            gpui::FontWeight::SEMIBOLD
                        } else {
                            gpui::FontWeight::NORMAL
                        })
                        .text_color(if is_sel {
                            theme.text
                        } else {
                            theme.text_muted
                        })
                        .child(label),
                )
        }));

    let mut body = scroll("family-preview-scroll");
    let mut footer: Option<gpui::Div> = None;

    if let Some(target) = selected {
        let items = state.transcript(target);
        let fetching = state.fetching.contains(&target.id);
        let has_older = state.older.contains_key(&target.id);
        let target_id_for_older = target.id.clone();

        body = body.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(theme.fonts.meta())
                        .text_color(theme.text_muted)
                        .child(format!(
                            "{} · {}",
                            target.harness.label(),
                            target.state.label()
                        )),
                )
                .when(has_older, |row| {
                    row.child(
                        action(theme, "btn-family-load-older", "加载更早")
                            .bg(theme.raised)
                            .border_1()
                            .border_color(theme.line)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.load_inspector_page(&target_id_for_older, true, cx);
                            })),
                    )
                }),
        );

        if fetching && items.is_empty() {
            body = body.child(
                div()
                    .py(px(16.))
                    .text_size(theme.fonts.caption())
                    .text_color(theme.text_muted)
                    .child("正在载入对照消息…"),
            );
        } else if items.is_empty() {
            body = body.child(
                div()
                    .py(px(16.))
                    .text_size(theme.fonts.caption())
                    .text_color(theme.text_muted)
                    .child("暂无可预览消息"),
            );
        } else {
            for (ix, item) in items.iter().enumerate() {
                let (role_label, text) = match item {
                    TranscriptItem::UserMessage { content, .. } => ("用户", content.as_str()),
                    TranscriptItem::AssistantMessage { content, .. } => ("助手", content.as_str()),
                    TranscriptItem::ToolCall(rec) => ("工具", rec.summary.as_str()),
                    TranscriptItem::Interaction { card, .. } => ("交互", card.summary.as_str()),
                    TranscriptItem::SystemNotice { content, .. } => ("系统", content.as_str()),
                };
                body = body.child(
                    div()
                        .id(("family-msg-row", ix))
                        .p(px(10.))
                        .rounded(theme.r_md)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            div()
                                .text_size(theme.fonts.meta())
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text_muted)
                                .child(role_label),
                        )
                        .child(
                            div()
                                .text_size(theme.fonts.caption())
                                .text_color(theme.text)
                                .whitespace_normal()
                                .child(text.chars().take(600).collect::<String>()),
                        ),
                );
            }
        }

        let origin_open = main_thread.id.clone();
        let target_open = target.id.clone();
        let origin_swap = main_thread.id.clone();
        let target_swap = target.id.clone();
        footer = Some(
            div()
                .h(px(48.))
                .px(px(12.))
                .flex_shrink_0()
                .border_t_1()
                .border_color(theme.line)
                .bg(theme.panel)
                .flex()
                .items_center()
                .justify_end()
                .gap(px(8.))
                .child(
                    action(theme, "btn-family-open-main", "在主区打开")
                        .bg(theme.raised)
                        .border_1()
                        .border_color(theme.line)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.switch_comparison(
                                &origin_open,
                                &target_open,
                                false,
                                window,
                                cx,
                            );
                        })),
                )
                .child(
                    action(theme, "btn-family-swap-main", "与主区交换")
                        .bg(theme.brand)
                        .text_color(theme.brand_fg)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.switch_comparison(&origin_swap, &target_swap, true, window, cx);
                        })),
                ),
        );
    }

    div()
        .size_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(selector_bar)
        .child(body)
        .children(footer)
        .into_any_element()
}

fn render_background_page(
    theme: &GpuiTheme,
    props: &RightPanelRenderProps<'_>,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let ctx = build_session_context(props.store);
    let mut body = scroll("background-tasks-scroll");
    let has_agy_bg = ctx.agy_background.as_ref().is_some_and(|bg| {
        !bg.tasks.is_empty() || !bg.subagents.is_empty() || !bg.summary.trim().is_empty()
    });
    if !has_agy_bg && ctx.running_tools.is_empty() {
        return body
            .child(
                div()
                    .py(px(20.))
                    .text_size(theme.fonts.caption())
                    .text_color(theme.text_muted)
                    .child("当前会话暂无后台任务或运行中子代理"),
            )
            .into_any_element();
    }

    if let Some(bg) = ctx.agy_background {
        if !bg.summary.trim().is_empty() {
            body = body.child(
                div()
                    .px(px(10.))
                    .py(px(8.))
                    .rounded(theme.r_md)
                    .bg(theme.inset)
                    .border_1()
                    .border_color(theme.line)
                    .text_size(theme.fonts.caption())
                    .text_color(theme.text)
                    .child(format!("{} · {}", bg.summary, bg.native_status)),
            );
        }
        for (ix, task) in bg.tasks.into_iter().enumerate() {
            let tool_id = task.tool_item_id.clone();
            let can_jump = !tool_id.trim().is_empty();
            body = body.child(
                card(theme)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(theme.fonts.caption())
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .child(task.tool_name),
                            )
                            .child(
                                div()
                                    .text_size(theme.fonts.meta())
                                    .text_color(theme.text_muted)
                                    .child(task.status),
                            ),
                    )
                    .child(
                        div()
                            .text_size(theme.fonts.caption())
                            .text_color(theme.text_muted)
                            .child(task.summary),
                    )
                    .when(can_jump, |c| {
                        c.child(
                            action(theme, format!("btn-bg-task-jump-{ix}"), "定位原工具卡")
                                .bg(theme.inset)
                                .border_1()
                                .border_color(theme.line)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.jump_to_transcript_tool_item(tool_id.clone(), cx);
                                })),
                        )
                    }),
            );
        }
        for (ix, sub) in bg.subagents.into_iter().enumerate() {
            let tool_id = sub.tool_item_id.clone();
            let can_jump = !tool_id.trim().is_empty();
            let role_label = sub.role.unwrap_or_else(|| "子代理".to_string());
            body = body.child(
                card(theme)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(theme.fonts.caption())
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .child(role_label),
                            )
                            .child(
                                div()
                                    .text_size(theme.fonts.meta())
                                    .text_color(theme.text_muted)
                                    .child(sub.status),
                            ),
                    )
                    .child(
                        div()
                            .text_size(theme.fonts.caption())
                            .text_color(theme.text_muted)
                            .child(sub.description),
                    )
                    .when(can_jump, |c| {
                        c.child(
                            action(theme, format!("btn-bg-sub-jump-{ix}"), "定位原工具卡")
                                .bg(theme.inset)
                                .border_1()
                                .border_color(theme.line)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.jump_to_transcript_tool_item(tool_id.clone(), cx);
                                })),
                        )
                    }),
            );
        }
    }

    for (ix, tool) in ctx.running_tools.into_iter().enumerate() {
        let tool_id = tool.tool_item_id.clone();
        body = body.child(
            card(theme)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(theme.fonts.caption())
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child(tool.tool_name),
                        )
                        .child(
                            div()
                                .text_size(theme.fonts.meta())
                                .text_color(theme.signal_running_ink)
                                .child("运行中"),
                        ),
                )
                .child(
                    div()
                        .text_size(theme.fonts.caption())
                        .text_color(theme.text_muted)
                        .child(tool.summary),
                )
                .child(
                    action(theme, format!("btn-run-tool-jump-{ix}"), "定位原工具卡")
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.jump_to_transcript_tool_item(tool_id.clone(), cx);
                        })),
                ),
        );
    }

    body.into_any_element()
}

// ============================================================================
// AC-3: `上下文` Tab (Token Window Distribution + Mounted Context + Shortcuts)
// ============================================================================

fn render_context_tab(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    confirmed_slash: Option<&crate::composer::slash::ConfirmedSlashCommand>,
    library_entity: &Entity<files::LibraryPanelState>,
    copied_key: Option<&str>,
    focus_rings: &crate::theme::FocusRingRegistry,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let thread_scope = context_dismiss_scope_key(store);
    let dismissed_opt = library_entity
        .read(cx)
        .dismissed_context_keys
        .get(&thread_scope)
        .cloned();
    let hidden_count = dismissed_opt.as_ref().map_or(0, BTreeSet::len);
    let breakdown = compute_context_token_breakdown(store, dismissed_opt.as_ref());
    let mounted = collect_mounted_context_items(store, confirmed_slash, dismissed_opt.as_ref());
    let (next_send_items, history_items): (Vec<MountedContextItem>, Vec<MountedContextItem>) =
        mounted
            .into_iter()
            .partition(|item| item.origin != MountedContextOrigin::History);
    let ctx = build_session_context(store);
    let fh_open_monitor = focus_rings.handle("btn-session-open-monitor", cx);
    let press_bg = theme.press_bg();

    let copy_path_target = if !ctx.is_remote {
        store
            .active_display_thread()
            .and_then(|t| store.thread_worktree_for(&t.id))
            .map(|wt| wt.path.clone())
            .or_else(|| ctx.project_subpath.clone())
    } else {
        None
    };
    let copy_path_label = if !ctx.is_remote
        && store
            .active_display_thread()
            .and_then(|t| store.thread_worktree_for(&t.id))
            .is_some()
    {
        "复制 Worktree 路径"
    } else {
        "复制工作区路径"
    };
    let path_copied = copied_key == Some("context-worktree-path");
    let summary_markdown = build_session_summary_markdown(store);

    let render_mounted_row = |ix: usize,
                              group_tag: &'static str,
                              item: MountedContextItem,
                              lib_rm: Entity<files::LibraryPanelState>,
                              scope_rm: String,
                              cx: &mut Context<WorkbenchShell>| {
        let key_rm = item.key.clone();
        let label_rm = item.label.clone();
        let kind_rm = item.kind.clone();
        let action_kind = item.action;
        let needle = item.locate_needle.clone();
        let (action_label, action_icon) = match action_kind {
            MountedContextAction::Remove => ("从草稿移除", IconName::X),
            MountedContextAction::Locate => ("定位到输入框", IconName::ArrowRight),
            MountedContextAction::Hide => ("隐藏记录", IconName::EyeOff),
        };
        div()
            .id(SharedString::from(format!("context-mounted-{group_tag}-{ix}")))
            .w_full()
            .px(px(10.))
            .py(px(6.))
            .rounded(px(7.))
            .bg(theme.raised)
            .border_1()
            .border_color(theme.line)
            .flex()
            .items_center()
            .gap(px(8.))
            .child(
                svg()
                    .path(item.icon.path())
                    .size(px(14.))
                    .flex_shrink_0()
                    .text_color(theme.text_muted),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .text_size(theme.fonts.meta())
                    .text_color(theme.text)
                    .truncate()
                    .child(item.label),
            )
            .child(
                div()
                    .px(px(5.))
                    .h(px(18.))
                    .rounded(px(4.))
                    .bg(theme.inset)
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .text_size(theme.fonts.meta())
                    .text_color(theme.text_muted)
                    .child(item.badge),
            )
            .child(
                div()
                    .id(SharedString::from(format!(
                        "btn-context-unmount-{group_tag}-{ix}"
                    )))
                    .h(px(24.))
                    .px(px(6.))
                    .flex_shrink_0()
                    .rounded(px(5.))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover).text_color(theme.text))
                    .active(|s| s.bg(theme.active))
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .text_size(theme.fonts.meta())
                    .text_color(theme.text_muted)
                    .on_click(cx.listener(move |this, _, window, cx| match action_kind {
                        MountedContextAction::Remove => {
                            match &kind_rm {
                                MountedContextKind::ThreadRef {
                                    uri,
                                    is_draft: true,
                                } => {
                                    this.remove_draft_reference(uri.clone(), cx);
                                }
                                MountedContextKind::DraftImage { attachment_id } => {
                                    this.remove_draft_image(attachment_id.clone(), cx);
                                }
                                MountedContextKind::Skill { .. } => {
                                    this.clear_active_confirmed_slash_command(window, cx);
                                }
                                _ => {}
                            }
                            this.show_toast(
                                ToastTone::Info,
                                format!("已从草稿移除：{label_rm}"),
                                cx,
                            );
                            cx.notify();
                        }
                        MountedContextAction::Locate => {
                            this.focus_composer_and_locate(needle.as_deref(), window, cx);
                        }
                        MountedContextAction::Hide => {
                            lib_rm.update(cx, |lib, cx| {
                                lib.dismiss_context_item(scope_rm.clone(), key_rm.clone());
                                cx.notify();
                            });
                            this.show_toast(
                                ToastTone::Info,
                                format!("已隐藏历史记录（仅当前视图）：{label_rm}"),
                                cx,
                            );
                            cx.notify();
                        }
                    }))
                    .child(
                        svg()
                            .path(action_icon.path())
                            .size(px(12.))
                            .text_color(theme.text_muted),
                    )
                    .child(action_label),
            )
    };

    let lib_restore = library_entity.clone();
    let scope_restore = thread_scope.clone();
    let total_prefix = if breakdown.is_estimated {
        "约 "
    } else {
        "引擎上报 "
    };
    let window_label = match breakdown.window_source {
        TokenWindowSource::Unknown => "窗口未知".to_string(),
        TokenWindowSource::HarnessReported | TokenWindowSource::ModelCatalog => {
            format!("/ {}", format_tokens_with_commas(breakdown.window_tokens))
        }
    };
    let pct_label = match breakdown.window_source {
        TokenWindowSource::Unknown => "—".to_string(),
        TokenWindowSource::HarnessReported | TokenWindowSource::ModelCatalog => {
            format!("{:.1}%", breakdown.utilization_pct)
        }
    };

    scroll("right-panel-context-tab")
        .gap(px(0.))
        // Section 1: Token Context Window & Distribution Bar
        .child(
            div()
                .id("context-section-tokens")
                .py(px(18.))
                .border_b_1()
                .border_color(theme.line)
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(7.))
                                .child(
                                    div()
                                        .text_size(theme.fonts.ui_sm())
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .child("上下文窗口"),
                                )
                                .child(
                                    div()
                                        .text_size(theme.fonts.meta())
                                        .text_color(theme.text_muted)
                                        .child("Tokens"),
                                ),
                        )
                        .child(
                            div()
                                .px(px(6.))
                                .h(px(20.))
                                .rounded(theme.r_chip)
                                .bg(theme.inset)
                                .border_1()
                                .border_color(theme.line)
                                .flex()
                                .items_center()
                                .text_size(theme.fonts.meta())
                                .text_color(theme.text_muted)
                                .child(if breakdown.is_estimated {
                                    "总量约估 · 估算分布"
                                } else {
                                    "总量实报 · 估算分布"
                                }),
                        ),
                )
                // Total / Window + Percentage readout
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .font_features(theme.tabular_nums())
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(5.))
                                .child(
                                    div()
                                        .text_size(theme.fonts.caption())
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .child(format!(
                                            "{total_prefix}{}",
                                            format_tokens_with_commas(breakdown.total_tokens)
                                        )),
                                )
                                .child(
                                    div()
                                        .text_size(theme.fonts.meta())
                                        .text_color(theme.text_muted)
                                        .child(window_label),
                                ),
                        )
                        .child(
                            div()
                                .text_size(theme.fonts.meta())
                                .text_color(theme.text_muted)
                                .child(pct_label),
                        ),
                )
                // Stacked horizontal distribution bar (.ctxbar)
                .child(
                    div()
                        .id("context-token-bar")
                        .w_full()
                        .h(px(10.))
                        .rounded(px(4.))
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .overflow_hidden()
                        .flex()
                        .flex_row()
                        .gap(px(2.))
                        .children(breakdown.segments.into_iter().filter_map(|seg| {
                            let denom = if breakdown.window_tokens > 0 {
                                breakdown.window_tokens
                            } else {
                                breakdown.total_tokens
                            };
                            if seg.tokens == 0 || denom == 0 {
                                return None;
                            }
                            let frac = ((seg.tokens as f64) / (denom as f64)).clamp(0.015, 1.0)
                                as f32;
                            Some(
                                div()
                                    .h_full()
                                    .w(gpui::relative(frac))
                                    .bg(seg.kind.color(theme)),
                            )
                        })),
                )
                // 4 category legend rows (.legend)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(7.))
                        .children(breakdown.segments.into_iter().map(|seg| {
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .size(px(7.))
                                        .rounded_full()
                                        .flex_shrink_0()
                                        .bg(seg.kind.color(theme)),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .text_size(theme.fonts.caption())
                                        .text_color(theme.text_muted)
                                        .child(seg.kind.label()),
                                )
                                .child(
                                    div()
                                        .font(theme.fonts.mono_font.clone())
                                        .font_features(theme.tabular_nums())
                                        .text_size(theme.fonts.meta())
                                        .text_color(theme.text)
                                        .child(format_tokens_with_commas(seg.tokens)),
                                )
                        })),
                ),
        )
        // Section 2A: Next-send editable draft items (`下次发送`)
        .child(
            div()
                .id("context-section-next-send")
                .py(px(16.))
                .border_b_1()
                .border_color(theme.line)
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(theme.fonts.ui_sm())
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child("下次发送"),
                        )
                        .child(
                            div()
                                .px(px(6.))
                                .h(px(20.))
                                .rounded(px(5.))
                                .bg(theme.hover)
                                .flex()
                                .items_center()
                                .font(theme.fonts.mono_font.clone())
                                .font_features(theme.tabular_nums())
                                .text_size(theme.fonts.meta())
                                .text_color(theme.text_muted)
                                .child(next_send_items.len().to_string()),
                        ),
                )
                .when(next_send_items.is_empty(), |sec| {
                    sec.child(
                        div()
                            .py(px(4.))
                            .text_size(theme.fonts.meta())
                            .text_color(theme.text_muted)
                            .child("草稿暂无附加图片、引用或指令（可使用 @ 或 / 添加）"),
                    )
                })
                .children(next_send_items.into_iter().enumerate().map(|(ix, item)| {
                    render_mounted_row(
                        ix,
                        "draft",
                        item,
                        library_entity.clone(),
                        thread_scope.clone(),
                        cx,
                    )
                })),
        )
        // Section 2B: Historical session records (`会话中出现过`, view-only hide)
        .child(
            div()
                .id("context-section-mounted")
                .py(px(16.))
                .border_b_1()
                .border_color(theme.line)
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .text_size(theme.fonts.ui_sm())
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .child("会话中出现过"),
                                )
                                .child(
                                    div()
                                        .px(px(6.))
                                        .h(px(20.))
                                        .rounded(px(5.))
                                        .bg(theme.hover)
                                        .flex()
                                        .items_center()
                                        .font(theme.fonts.mono_font.clone())
                                        .font_features(theme.tabular_nums())
                                        .text_size(theme.fonts.meta())
                                        .text_color(theme.text_muted)
                                        .child(history_items.len().to_string()),
                                ),
                        )
                        .when(hidden_count > 0, |row| {
                            row.child(
                                div()
                                    .id("btn-context-restore-hidden")
                                    .px(px(6.))
                                    .h(px(22.))
                                    .rounded(theme.r_control)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover))
                                    .flex()
                                    .items_center()
                                    .text_size(theme.fonts.meta())
                                    .text_color(theme.brand)
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        lib_restore.update(cx, |lib, cx| {
                                            lib.dismissed_context_keys.remove(&scope_restore);
                                            cx.notify();
                                        });
                                        cx.notify();
                                    }))
                                    .child(format!("恢复隐藏 {hidden_count} 项")),
                            )
                        }),
                )
                .when(history_items.is_empty(), |sec| {
                    sec.child(
                        div()
                            .py(px(4.))
                            .text_size(theme.fonts.meta())
                            .text_color(theme.text_muted)
                            .child(if hidden_count > 0 {
                                "历史记录已在当前视图隐藏（不影响模型上下文与 Token）"
                            } else {
                                "历史消息中尚未记录文件、Skill 或会话引用"
                            }),
                    )
                })
                .children(history_items.into_iter().enumerate().map(|(ix, item)| {
                    render_mounted_row(
                        ix,
                        "hist",
                        item,
                        library_entity.clone(),
                        thread_scope.clone(),
                        cx,
                    )
                })),
        )
        // Section 3: Compact Session Environment + Quick Actions
        .child(
            div()
                .id("context-section-shortcuts")
                .py(px(18.))
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(
                    div()
                        .text_size(theme.fonts.ui_sm())
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child("快捷操作"),
                )
                // Compact environment summary card
                .child(
                    div()
                        .rounded(theme.r_shell)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .p(px(10.))
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(info_kv_row(theme, "引擎", ctx.harness.label().to_string(), false))
                        .when_some(ctx.model_thinking_label.clone(), |c, model| {
                            c.child(info_kv_row(theme, "模型", model, true))
                        })
                        .child(info_kv_row(theme, "分支", ctx.branch_label.clone(), true))
                        .child(info_kv_row(theme, "主机", ctx.host_label.clone(), true)),
                )
                // Shortcut 1: Copy Worktree / Workspace Path
                .when_some(copy_path_target, |sec, target_path| {
                    sec.child(
                        div()
                            .id("btn-context-copy-worktree-path")
                            .w_full()
                            .px(px(10.))
                            .py(px(8.))
                            .rounded(px(7.))
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .active(move |s| s.bg(press_bg))
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.copy_text_to_clipboard(
                                    "context-worktree-path".to_string(),
                                    target_path.clone(),
                                    cx,
                                );
                                this.show_toast(ToastTone::Success, "已复制路径到剪贴板", cx);
                            }))
                            .child(
                                svg()
                                    .path(if path_copied {
                                        IconName::Check.path()
                                    } else {
                                        IconName::Copy.path()
                                    })
                                    .size(px(15.))
                                    .text_color(if path_copied {
                                        theme.good_ink
                                    } else {
                                        theme.text_muted
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(theme.fonts.caption())
                                    .text_color(theme.text)
                                    .child(if path_copied {
                                        "已复制路径"
                                    } else {
                                        copy_path_label
                                    }),
                            ),
                    )
                })
                // Shortcut 2: Export Session Summary
                .child(
                    div()
                        .id("btn-context-export-summary")
                        .w_full()
                        .px(px(10.))
                        .py(px(8.))
                        .rounded(px(7.))
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(move |s| s.bg(press_bg))
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.copy_text_to_clipboard(
                                "context-export-summary".to_string(),
                                summary_markdown.clone(),
                                cx,
                            );
                            this.show_toast(ToastTone::Success, "已导出会话总结到剪贴板", cx);
                        }))
                        .child(
                            svg()
                                .path(IconName::FileText.path())
                                .size(px(15.))
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .text_size(theme.fonts.caption())
                                .text_color(theme.text)
                                .child("导出会话总结"),
                        ),
                )
                // Shortcut 3: Open System Monitor (SettingsSection::Monitor, preserves P0 Red Line 8)
                .child(crate::theme::with_neutral_focus(
                    div()
                        .id("btn-session-open-monitor")
                        .w_full()
                        .px(px(10.))
                        .py(px(8.))
                        .rounded(px(7.))
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(move |s| s.bg(press_bg))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.open_settings(Some(SettingsSection::Monitor), cx);
                        }))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(10.))
                                .child(
                                    svg()
                                        .path(IconName::Activity.path())
                                        .size(px(15.))
                                        .text_color(theme.text_muted),
                                )
                                .child(
                                    div()
                                        .text_size(theme.fonts.caption())
                                        .text_color(theme.text)
                                        .child("查看系统监控 ↗"),
                                ),
                        )
                        .child(
                            svg()
                                .path(IconName::ChevronRight.path())
                                .size(px(13.))
                                .text_color(theme.text_faint),
                        ),
                    &fh_open_monitor,
                    theme,
                )),
        )
}

fn info_kv_row(
    theme: &GpuiTheme,
    label: &'static str,
    value: String,
    mono: bool,
) -> impl IntoElement {
    div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.))
        .child(
            div()
                .text_size(theme.fonts.meta())
                .text_color(theme.text_faint)
                .flex_shrink_0()
                .child(label),
        )
        .child(
            div()
                .min_w(px(0.))
                .when(mono, |el| {
                    el.font(theme.fonts.mono_font.clone())
                        .font_features(theme.tabular_nums())
                })
                .text_size(theme.fonts.meta())
                .text_color(theme.text_muted)
                .truncate()
                .child(value),
        )
}

// ============================================================================
// Lightweight Pending Approval Handler (zero capability loss when approvals exist)
// ============================================================================

fn pending(
    theme: &GpuiTheme,
    p: &RightPanelRenderProps<'_>,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let state = &p.files.panel;
    let selected = state.selected.as_ref().unwrap();
    let key = &selected.key;
    let back_fh = p.focus_rings.handle("btn-inspector-subpage-back", cx);
    let mut root = div()
        .size_full()
        .flex()
        .flex_col()
        .child(render_subpage_header(
            theme,
            InspectorPage::Pending,
            p.return_page,
            Some(selected.title.clone()),
            &back_fh,
            cx,
        ));
    let list = requests(p.store);
    let mut body = scroll(format!("approval-evidence-{:?}", selected.key));
    let detail = state.detail(p.store, key);
    let busy = state.submitting.as_ref() == Some(key);
    let receipt = state.receipts.get(key);
    let live = list
        .iter()
        .any(|r| &r.key == key && r.kind == selected.kind);
    if let Some(msg) = receipt {
        body = body.child(card(theme).child(msg.clone()));
    } else if busy {
        body = body.child(card(theme).child("正在提交 · 等待回执"));
    } else if !live {
        body = body.child(
            card(theme)
                .child("请求已失效 · 不可操作")
                .child(
                    action(theme, "btn-expired-back-to-pending", "返回待处理")
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_pending_list(window, cx);
                        })),
                ),
        );
    } else if selected.kind == PendingInteractionKind::Question {
        let k = key.clone();
        body = body.child(card(theme).child(selected.summary.clone()).child(
            action(theme, "open-question", "前往会话回答").on_click(cx.listener(
                move |this, _, window, cx| {
                    if k.remote {
                        this.open_remote_thread_at_interaction(
                            k.host.clone(),
                            k.thread.clone(),
                            Some(k.workspace.clone()),
                            Some(k.interaction.clone()),
                            window,
                            cx,
                        );
                    } else {
                        this.select_thread(
                            k.thread.clone(),
                            Some(k.interaction.clone()),
                            window,
                            cx,
                        );
                    }
                },
            )),
        ));
    } else {
        let mut evidence = card(theme)
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(detail.map_or("待审批", |d| d.target.label())),
            )
            .child(selected.summary.clone());
        if let Some(d) = detail {
            if let Some(command) = d.command.clone() {
                let copy = format!("approval-copy-{}", key.interaction);
                evidence = evidence.child(
                    div()
                        .rounded(theme.r_md)
                        .p(px(12.))
                        .bg(theme.inset)
                        .child(
                            div()
                                .flex()
                                .justify_between()
                                .items_center()
                                .child(div().text_color(theme.text_muted).child("完整命令"))
                                .child(
                                    action(
                                        theme,
                                        "copy-command",
                                        if p.copied_key == Some(copy.as_str()) {
                                            "已复制"
                                        } else {
                                            "复制"
                                        },
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            this.copy_text_to_clipboard(
                                                copy.clone(),
                                                command.clone(),
                                                cx,
                                            )
                                        },
                                    )),
                                ),
                        )
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .whitespace_normal()
                                .child(d.command.clone().unwrap_or_default()),
                        ),
                );
            }
            if let Some(cwd) = &d.cwd {
                evidence = evidence.child(format!("工作目录   {cwd}"));
            }
            if let Some(reason) = &d.reason {
                evidence = evidence.child(reason.clone());
            }
            for (i, file) in d.diff_files.iter().enumerate() {
                evidence = evidence.child(render_unified_diff_file(
                    theme,
                    format!("approval-diff-{i}").into(),
                    file,
                    false,
                    None,
                    true,
                    true,
                    None,
                ));
            }
        } else {
            evidence = evidence.child(div().text_color(theme.text_muted).child(if key.remote {
                "远端仅同步了摘要，需在来源会话核对完整证据后批准。"
            } else {
                "尚未取得完整审批证据，批准已停用。"
            }));
        }
        body = body.child(evidence).child(
            div()
                .flex_shrink_0()
                .p(px(12.))
                .rounded(theme.r_md)
                .bg(theme.inset)
                .text_color(theme.text_muted)
                .child("四元组绑定校验")
                .child(format!(
                    "主机  {}\n工作区  {}\n线程  {}\n请求  {}",
                    key.host, key.workspace, key.thread, key.interaction
                ))
                .child("仅处理当前请求，下一项需重新选中。"),
        );
        let show = state.expanded_reason.as_ref() == Some(key);
        let mut bar = div()
            .flex_shrink_0()
            .px(px(12.))
            .border_t_1()
            .border_color(theme.glass_edge)
            .bg(theme.panel)
            .when(!p.metrics.right_panel_is_drawer, |el| {
                drawer_glass(el, theme)
            });
        if show && let Some(input) = state.reasons.get(key) {
            bar = bar.child(
                div()
                    .pt(px(10.))
                    .child(Textarea::new(input).text_size(px(theme.typo.ui_size))),
            );
        }
        let reject = key.clone();
        let reason = key.clone();
        let approve = key.clone();
        let mut controls = div()
            .h(px(64.))
            .flex()
            .items_center()
            .gap(px(4.))
            .child(
                action(theme, "reject", "拒绝")
                    .text_color(theme.bad)
                    .flex_shrink_0()
                    .on_click(cx.listener(move |this, _, _, cx| this.decide(&reject, false, cx))),
            )
            .child(
                action(theme, "reason", if show { "收起理由" } else { "填写理由" })
                    .flex_shrink_0()
                    .text_color(theme.text_muted)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.toggle_reason(&reason, window, cx)
                    })),
            )
            .child(div().flex_1());
        let label = match detail.map(|d| d.target) {
            Some(workbench_core::model::ApprovalTargetKind::Command) => "的命令",
            Some(workbench_core::model::ApprovalTargetKind::FileChange) => "的改动",
            _ => "的请求",
        };
        if detail.is_some() && state.submitting.is_none() && key.pending(p.store) {
            controls = controls.child(
                action(theme, "approve", format!("批准{}{label}", selected.name))
                    .bg(theme.text)
                    .text_color(theme.panel)
                    .h(px(36.))
                    .px(px(12.))
                    .hover(|s| s.bg(theme.text_muted))
                    .active(|s| s.bg(theme.text_muted))
                    .on_click(cx.listener(move |this, _, _, cx| this.decide(&approve, true, cx))),
            );
        }
        bar = bar.child(controls);
        return root
            .child(other_requests(theme, body, list, key, cx))
            .child(bar)
            .into_any_element();
    }
    root = root.child(other_requests(theme, body, list, key, cx));
    root.into_any_element()
}

fn other_requests(
    theme: &GpuiTheme,
    mut body: gpui::Stateful<gpui::Div>,
    list: Vec<Request>,
    key: &Target,
    cx: &mut Context<WorkbenchShell>,
) -> gpui::Stateful<gpui::Div> {
    for (i, req) in list.into_iter().filter(|r| &r.key != key).enumerate() {
        body = body.child(
            action(
                theme,
                format!("target-{i}"),
                format!("选为当前 · {} · {}", req.title, req.summary),
            )
            .flex_shrink_0()
            .bg(theme.raised)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_pending_request(req.clone(), window, cx);
            })),
        );
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_core::model::{
        ActiveRemoteThreadState, AgyBackgroundSubagentItem, AgyBackgroundTaskItem,
        PendingInteractionRef, ThreadRunState, ThreadWorktreeInfo,
    };
    use workbench_core::peer::RemoteThreadSummary;

    #[test]
    fn wo039_child_preview_and_swap_keep_parent_and_child_drafts_separate() {
        let mut store = WorkbenchStore::with_demo_data();
        let parent = store.active_thread_id.clone().unwrap();
        let mut child = store.active_thread().unwrap().clone();
        child.id = "wo039-child".into();
        child.parent_thread_id = Some(parent.clone());
        let id = child.id.clone();
        store.threads.push(child);
        store.set_draft(Some(&parent), "父草稿".into());
        store.set_draft(Some(&id), "子草稿".into());
        assert!(children(&store).iter().any(|t| t.id == id));
        assert_eq!(store.active_thread_id.as_ref(), Some(&parent));
        assert!(store.select_thread(&id, None));
        assert!(children(&store).iter().any(|t| t.id == parent));
        assert!(store.select_thread(&parent, None));
        assert_eq!(store.draft_for(Some(&parent)), "父草稿");
        assert_eq!(store.draft_for(Some(&id)), "子草稿");
    }

    #[test]
    fn wo039_rejection_keeps_note_without_resolving_another_request() {
        use workbench_core::model::InteractionResolution;
        let mut store = WorkbenchStore::with_demo_data();
        let previous = store.active_thread_id.clone();
        let panel = PanelState::default();
        let request = requests(&store)
            .into_iter()
            .find(|r| r.key.interaction == "req-approve-patch-window")
            .unwrap();
        let k = request.key;
        assert!(!panel.detail(&store, &k).unwrap().diff_files.is_empty());
        assert!(store.resolve_approval(
            &k.thread,
            &k.interaction,
            false,
            Some("先跑测试".into())
        ));
        assert!(!k.pending(&store));
        assert!(!store.resolve_approval(&k.thread, &k.interaction, true, None));
        let thread = store.threads.iter().find(|t| t.id == k.thread).unwrap();
        assert!(thread.transcript.iter().any(|item| matches!(item,
            TranscriptItem::Interaction { card, .. } if card.id == k.interaction &&
            matches!(&card.resolution, Some(InteractionResolution::Rejected { note: Some(n) }) if n == "先跑测试")
        )));
        assert!(
            thread
                .pending_interactions
                .iter()
                .any(|r| r.id != k.interaction)
        );
        assert_eq!(store.active_thread_id, previous);
    }

    #[test]
    fn wo039_approval_checks_each_coordinate_and_pending_state() {
        let mut store = WorkbenchStore::with_demo_data();
        store.threads[0].pending_interactions = vec![PendingInteractionRef {
            id: "req".into(),
            kind: PendingInteractionKind::Approval,
            summary: "write".into(),
        }];
        let key = requests(&store)[0].key.clone();
        assert!(key.pending(&store));
        for i in 0..4 {
            let mut wrong = key.clone();
            match i {
                0 => wrong.host.push('!'),
                1 => wrong.workspace.push('!'),
                2 => wrong.thread.push('!'),
                _ => wrong.interaction.push('!'),
            }
            assert!(!wrong.pending(&store));
        }
        store.threads[0].pending_interactions.clear();
        assert!(!key.pending(&store));
    }

    #[test]
    fn v4_20_session_context_builds_local_hierarchy_worktree_and_background_without_memory_telemetry()
    {
        let mut store = WorkbenchStore::with_demo_data();
        let parent_id = store.active_thread_id.clone().expect("active thread");
        store.set_thread_worktree(
            parent_id.clone(),
            ThreadWorktreeInfo {
                path: "D:/Projects/demo-wt".into(),
                branch: "feat/right-panel-v4".into(),
                base_ref: Some("main".into()),
            },
        );
        let child_id = "thr-child-sub-1".to_string();
        let mut child = store.active_thread().unwrap().clone();
        child.id = child_id.clone();
        child.title = "子代理：校验右栏布局".into();
        child.parent_thread_id = Some(parent_id.clone());
        store.threads.push(child);

        store.apply_agy_background_status_updated(
            parent_id.clone(),
            AgyBackgroundStatus {
                detached_task_count: 1,
                running_subagent_count: 1,
                wake_observing: true,
                native_status: "running".into(),
                keepalive_active: true,
                summary: "后台监听中".into(),
                tasks: vec![AgyBackgroundTaskItem {
                    task_id: "bg-1".into(),
                    tool_item_id: "tool-bg-1".into(),
                    tool_name: "run_command".into(),
                    summary: "cargo test".into(),
                    status: "运行中".into(),
                }],
                subagents: vec![AgyBackgroundSubagentItem {
                    subagent_id: "sub-1".into(),
                    tool_item_id: "tool-sub-1".into(),
                    description: "Audit right panel".into(),
                    role: Some("Auditor".into()),
                    status: "运行中".into(),
                }],
            },
        );

        let ctx = build_session_context(&store);
        assert!(!ctx.is_remote);
        assert_eq!(ctx.session_id.as_deref(), Some(parent_id.as_str()));
        assert_eq!(ctx.branch_label, "feat/right-panel-v4");
        assert_eq!(ctx.branch_base_ref.as_deref(), Some("main"));
        assert_eq!(ctx.child_threads.len(), 1);
        assert_eq!(ctx.child_threads[0].thread_id, child_id);
        assert!(ctx.child_threads[0].clickable);

        // P0 Red Line 8: ensure no global/fake memory strings remain in right_panel/mod.rs UI.
        let src = include_str!("mod.rs");
        let ui_src = src.split("#[cfg(test)]").next().unwrap_or(src);
        assert!(!ui_src.contains("app.exe 私有工作集"));
        assert!(!ui_src.contains("Harness 进程树"));
        assert!(!ui_src.contains("btn-reclaim-idle-process"));
        assert!(!ui_src.contains("btn-toggle-background-host-mode"));
        assert!(ui_src.contains("查看系统监控 ↗"));
        assert!(ui_src.contains("SettingsSection::Monitor"));
    }

    #[test]
    fn v4_21_remote_session_context_never_leaks_local_workspace_or_children() {
        let mut store = WorkbenchStore::with_demo_data();
        let local_tid = store.active_thread_id.clone().expect("local thread");
        store.set_thread_worktree(
            local_tid.clone(),
            ThreadWorktreeInfo {
                path: "D:/LocalOnly/wt".into(),
                branch: "local-secret-branch".into(),
                base_ref: None,
            },
        );

        // Attach a remote thread while local thread remains selected in `active_thread_id`.
        store.active_remote_thread = Some(ActiveRemoteThreadState {
            host_id: "host-remote-01".into(),
            host_display_name: "Office-PC".into(),
            shared_workspace_id: "sws-remote-repo".into(),
            subscription_id: 42,
            summary: RemoteThreadSummary {
                host_id: "host-remote-01".into(),
                shared_workspace_id: "sws-remote-repo".into(),
                thread_id: "rthr-99".into(),
                title: "远端构建任务".into(),
                harness: HarnessKind::Pi,
                state: ThreadRunState::Running {
                    action_summary: "运行中".into(),
                },
                updated_label: "刚刚".into(),
                updated_at_ms: 1000,
                total_transcript_items: 0,
                parent_thread_id: None,
                delegation_request_id: None,
                delegation_phase: None,
                pending_interaction_count: 0,
            },
            items_by_seq: Default::default(),
            thread: ThreadSummary {
                id: "rthr-99".into(),
                workspace_id: "sws-remote-repo".into(),
                title: "远端构建任务".into(),
                harness: HarnessKind::Pi,
                native_session_id: None,
                model_id: None,
                thinking_level: None,
                state: ThreadRunState::Running {
                    action_summary: "运行中".into(),
                },
                updated_label: "刚刚".into(),
                updated_at_ms: 1000,
                turn_metrics: Default::default(),
                pending_interactions: Vec::<PendingInteractionRef>::new(),
                transcript: Vec::new(),
                archived_history_pages: Vec::new(),
                total_transcript_items: 0,
                earliest_loaded_seq: None,
                has_older_history: false,
                transcript_loaded: true,
                turn_changes: Vec::new(),
                has_unread_changes: false,
                parent_thread_id: None,
                delegation_request_id: None,
                delegation_phase: None,
                permission_mode: None,
            },
            resync_notice: None,
        });

        let ctx = build_session_context(&store);
        assert!(ctx.is_remote);
        assert_eq!(ctx.harness, HarnessKind::Pi);
        assert_eq!(ctx.project_label, "sws-remote-repo");
        assert_eq!(ctx.project_subpath, None);
        assert_eq!(ctx.branch_label, "远端工作区");
        assert_eq!(ctx.session_id.as_deref(), Some("rthr-99"));
        assert!(ctx.host_label.contains("Office-PC"));
        assert!(ctx.child_threads.is_empty());
        assert!(ctx.agy_background.is_none());
        assert_ne!(ctx.branch_label, "local-secret-branch");
    }

    #[test]
    fn wo051_v7_tabs_default_to_library_and_context_tab_computes_tokens_and_unmount() {
        // E1: InspectorPage is the single source of truth; Changes no longer maps to Library.
        assert_eq!(InspectorPage::default(), InspectorPage::Library);
        assert_eq!(
            InspectorPage::from_core_tab(RightPanelTab::Changes),
            InspectorPage::Changes
        );
        assert_eq!(
            InspectorPage::from_core_tab(RightPanelTab::Files),
            InspectorPage::Library
        );
        assert_eq!(
            InspectorPage::from_core_tab(RightPanelTab::Session),
            InspectorPage::Context
        );

        // E5: Draft text mentions get Locate action; history items get Hide action without
        // mutating token breakdown totals.
        let mut store = WorkbenchStore::with_demo_data();
        let active_key = store.active_composer_draft_key();
        store.set_draft(active_key.as_deref(), "/review 检查 @src/main.rs".into());
        let confirmed = crate::composer::slash::ConfirmedSlashCommand {
            name: "deploy".into(),
            kind: crate::composer::slash::ConfirmedSlashKind::AgyCommand,
        };
        let mounted = collect_mounted_context_items(&store, Some(&confirmed), None);
        assert!(mounted.iter().any(|m| {
            m.origin == MountedContextOrigin::ConfirmedSlash
                && m.action == MountedContextAction::Remove
        }));
        assert!(mounted.iter().any(|m| {
            m.origin == MountedContextOrigin::DraftText
                && m.action == MountedContextAction::Locate
                && m.label == "src/main.rs"
        }));

        // Hiding a historical record removes it from the history list but NEVER alters token totals.
        let hist_item = mounted
            .iter()
            .find(|m| m.origin == MountedContextOrigin::History)
            .cloned();
        let breakdown_before = compute_context_token_breakdown(&store, None);
        let seg_sum: u64 = breakdown_before.segments.iter().map(|s| s.tokens).sum();
        assert_eq!(seg_sum, breakdown_before.total_tokens);
        assert!(breakdown_before.window_tokens > 0);
        assert!(breakdown_before.segments_estimated);
        if let Some(hist) = hist_item {
            let mut dismissed = BTreeSet::new();
            dismissed.insert(hist.key.clone());
            let after = collect_mounted_context_items(&store, Some(&confirmed), Some(&dismissed));
            assert!(!after.iter().any(|m| m.key == hist.key));
            let breakdown_after = compute_context_token_breakdown(&store, Some(&dismissed));
            assert_eq!(breakdown_before.total_tokens, breakdown_after.total_tokens);
        }
        assert_eq!(format_tokens_with_commas(128_000), "128,000");
        assert_eq!(format_tokens_with_commas(842), "842");
    }
}
