//! On-demand v4 inspector. The window titlebar owns mode switching.

pub mod files;

use std::collections::{BTreeMap, BTreeSet};

use gpui::{
    AnyElement, Context, Entity, InteractiveElement, IntoElement, ParentElement, ScrollHandle,
    SharedString, StatefulInteractiveElement, Styled, Task, WeakEntity, Window, div,
    prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::{Textarea, TextareaState};
use gpui_kit_assets::IconName;
use workbench_core::layout::{LayoutMetrics, RightPanelTab};
use workbench_core::model::{
    AgyBackgroundStatus, ApprovalDetail, DelegationBadge, DiffLineKind, HarnessKind,
    InteractionPayload, PendingInteractionKind, ThreadRunState, ThreadSummary, ToolStatus,
    TranscriptItem, WorkbenchStore, infer_peer_transport_kind,
};
use workbench_core::theme::{SignalPriority, ThemeMode};

use crate::cards::{render_diff_stat_pair, render_unified_diff_file};
use crate::layout::WorkbenchShell;
use crate::right_panel::files::{
    FilesTabRenderProps, GitGroup, GitRow, GitSnapshot, RightPanelFilesState, render_files_tab,
};
use crate::settings::SettingsSection;
use crate::theme::GpuiTheme;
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
    pub confirmed: bool,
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
    pub pending: bool,
    pub active_tab: RightPanelViewTab,
    pub store: &'a WorkbenchStore,
    pub collapsed_diff_files: &'a BTreeSet<String>,
    pub agy_background_expanded: bool,
    pub files: &'a RightPanelFilesState,
    pub copied_key: Option<&'a str>,
    pub focus_rings: &'a crate::theme::FocusRingRegistry,
    pub shell: WeakEntity<WorkbenchShell>,
}

/// Pure, unified session-context snapshot for the right-panel "会话" tab (`V4-20` & `V4-21`).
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
        Some(format!("thread://{}/{}", remote.host_id, remote.summary.thread_id))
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
        if is_remote {
            Some(SessionLinkItem {
                thread_id: pid.to_string(),
                title: format!("远端父会话 {pid}"),
                harness: t.harness,
                status_label: "远端".to_string(),
                clickable: false,
            })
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

    let child_threads = if !is_remote {
        if let Some(current) = active_thread {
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
        }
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

fn header(
    theme: &GpuiTheme,
    title: String,
    subtitle: String,
    cx: &mut Context<WorkbenchShell>,
) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .gap(px(8.))
        .px(px(16.))
        .h(px(68.))
        .flex_shrink_0()
        .bg(theme.panel)
        .border_b_1()
        .border_color(theme.line)
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .truncate()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_size(px(15.))
                        .child(title),
                )
                .child(
                    div()
                        .truncate()
                        .text_color(theme.text_muted)
                        .text_size(px(theme.typo.caption_size))
                        .child(subtitle),
                ),
        )
        .child(
            action(theme, "btn-close-right-panel", "✕")
                .on_click(cx.listener(|this, _, window, cx| this.close_right_panel(window, cx))),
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
    _window: &Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let store = props.store;
    let remote = store.active_remote_thread();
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
        .text_size(px(theme.typo.ui_sm_size))
        .line_height(px(20.))
        // Docking exposes the L1 shell already painted by the window. Only the overlay needs a backing.
        .when(props.metrics.right_panel_is_drawer, |el| {
            drawer_glass(el, theme)
        });
    if props.pending {
        if props.files.panel.selected.is_none() {
            return panel.child(crate::sidebar::render_pending_panel(theme, store, true, cx));
        }
        return panel.child(pending(theme, &props, cx));
    }
    match props.active_tab {
        RightPanelTab::Files => {
            let ws = store.active_thread_workspace().filter(|_| remote.is_none());
            panel = panel
                .child(header(
                    theme,
                    "文件".into(),
                    ws.map_or_else(|| "只读".into(), |w| w.name.clone()),
                    cx,
                ))
                .child(
                    div()
                        .flex_1()
                        .min_h(px(0.))
                        .p(px(12.))
                        .overflow_hidden()
                        .flex()
                        .flex_col()
                        .child(render_files_tab(
                            theme,
                            FilesTabRenderProps {
                                is_remote: remote.is_some(),
                                remote_host_label: remote.map(|r| r.host_display_name.as_str()),
                                workspace_name: ws.map(|w| w.name.as_str()),
                                workspace_path: ws.map(|w| w.path.as_str()),
                                files: props.files,
                                shell: props.shell.clone(),
                            },
                            cx,
                        )),
                );
        }
        RightPanelTab::Session => panel = panel.child(compare(theme, &props, cx)),
        RightPanelTab::Changes => panel = panel.child(changes(theme, &props, cx)),
    }
    panel
}

fn pending(
    theme: &GpuiTheme,
    p: &RightPanelRenderProps<'_>,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let state = &p.files.panel;
    let selected = state.selected.as_ref().unwrap();
    let key = &selected.key;
    let mut root = div().size_full().flex().flex_col().child(header(
        theme,
        selected.title.clone(),
        selected.subtitle.clone(),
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
    } else if busy || !live {
        body = body.child(card(theme).child(if busy {
            "正在提交 · 等待回执"
        } else {
            "请求已失效 · 不可操作"
        }));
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
            .on_click(cx.listener(move |this, _, _, cx| this.review_request(req.clone(), cx))),
        );
    }
    body
}

fn compare(
    theme: &GpuiTheme,
    p: &RightPanelRenderProps<'_>,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let state = &p.files.panel;
    let candidates = children(p.store);
    let mut root = div().size_full().flex().flex_col();
    let Some(t) = candidates
        .iter()
        .copied()
        .find(|t| Some(&t.id) == state.child.as_ref())
    else {
        return root
            .child(header(
                theme,
                "会话详情".into(),
                "暂无可对照的子会话".into(),
                cx,
            ))
            .child(scroll("session-info").child(render_session_tab(
                theme,
                p.store,
                p.store.active_display_thread(),
                p.agy_background_expanded,
                p.copied_key,
                p.focus_rings,
                cx,
            )))
            .into_any_element();
    };
    let main = p.store.active_display_thread().unwrap();
    let primary = t.id.clone();
    let swap = t.id.clone();
    let origin = main.id.clone();
    let swap_origin = origin.clone();
    let title = if main.parent_thread_id.as_ref() == Some(&t.id) {
        format!("父会话 · {}", t.title)
    } else {
        format!("{} · {}", numbered_title(p.store, t), t.title)
    };
    root = root
        .child(header(
            theme,
            title,
            format!("{} · 只读 · {}", t.harness.label(), t.state.label()),
            cx,
        ))
        .child(
            div()
                .flex()
                .px(px(12.))
                .py(px(6.))
                .gap(px(6.))
                .flex_shrink_0()
                .child(
                    action(theme, "promote", "提升为主会话").on_click(cx.listener(
                        move |this, _, window, cx| {
                            this.switch_comparison(&origin, &primary, false, window, cx)
                        },
                    )),
                )
                .child(
                    action(theme, "swap", "与主会话互换 ⇄").on_click(cx.listener(
                        move |this, _, window, cx| {
                            this.switch_comparison(&swap_origin, &swap, true, window, cx)
                        },
                    )),
                ),
        );
    if candidates.len() > 1 {
        let mut chips = div()
            .id("comparison-choices")
            .flex()
            .flex_shrink_0()
            .px(px(12.))
            .overflow_x_scroll();
        for (i, child) in candidates.iter().enumerate() {
            let id = child.id.clone();
            chips = chips.child(
                action(
                    theme,
                    format!("compare-{i}"),
                    if child.id == main.parent_thread_id.as_deref().unwrap_or("") {
                        "父会话".into()
                    } else {
                        numbered_title(p.store, child)
                    },
                )
                .flex_shrink_0()
                .when(child.id == t.id, |s| {
                    s.bg(theme.raised)
                        .border_1()
                        .border_color(theme.line_strong)
                })
                .on_click(cx.listener(move |this, _, _, cx| this.choose_child(id.clone(), cx))),
            );
        }
        root = root.child(chips);
    }
    let mut body = scroll(format!("compare-{}", t.id));
    if let Some(handle) = state.scrolls.get(&t.id) {
        body = body.track_scroll(handle);
    }
    let items = state.transcript(t);
    if let Some(result) = items.iter().rev().find_map(|item| match item {
        TranscriptItem::AssistantMessage {
            content,
            is_streaming: false,
            ..
        } => Some(content),
        _ => None,
    }) {
        let text = result.clone();
        body = body.child(
            card(theme)
                .border_l_2()
                .border_color(theme.good)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child("最新结论")
                        .child(action(theme, "copy-result", "复制").on_click(cx.listener(
                            move |this, _, _, cx| {
                                this.copy_text_to_clipboard("comparison".into(), text.clone(), cx)
                            },
                        ))),
                )
                .child(result.clone()),
        );
    }
    body = body.child(
        div()
            .text_color(theme.text_muted)
            .child("只读视图 · 指令请在主会话下达"),
    );
    if state.older.contains_key(&t.id) {
        let id = t.id.clone();
        body = body.child(
            action(theme, "load-more-child", "查看更早的消息")
                .flex_shrink_0()
                .on_click(
                    cx.listener(move |this, _, _, cx| this.load_inspector_page(&id, true, cx)),
                ),
        );
    }
    if items.is_empty() {
        body = body.child(if state.fetching.contains(&t.id) {
            "正在读取转录…"
        } else {
            "暂无可显示的消息"
        });
    }
    for (i, item) in items.iter().enumerate() {
        let (label, text) = match item {
            TranscriptItem::AssistantMessage { content, .. } => ("回复", content),
            TranscriptItem::UserMessage { content, .. } => ("提问", content),
            TranscriptItem::SystemNotice { content, .. } => ("通知", content),
            TranscriptItem::ToolCall(tool) => ("工具", &tool.summary),
            TranscriptItem::Interaction { card, .. } => ("交互", &card.summary),
        };
        let copy = text.clone();
        body = body.child(
            div()
                .flex_shrink_0()
                .line_height(px(24.))
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .items_center()
                        .text_color(theme.text_muted)
                        .child(label)
                        .child(action(theme, format!("copy-item-{i}"), "复制").on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.copy_text_to_clipboard(
                                    format!("comparison-{i}"),
                                    copy.clone(),
                                    cx,
                                )
                            }),
                        )),
                )
                .child(text.clone()),
        );
    }
    root.child(body).into_any_element()
}

fn render_session_tab(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    active_thread: Option<&ThreadSummary>,
    agy_background_expanded: bool,
    copied_key: Option<&str>,
    focus_rings: &crate::theme::FocusRingRegistry,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let ctx = build_session_context(store);
    let session_id_copied = copied_key == Some("right-session-id");
    let fh_copy_sid = focus_rings.handle("btn-copy-session-id", cx);
    let fh_open_monitor = focus_rings.handle("btn-session-open-monitor", cx);
    let press_bg = theme.press_bg();
    let agy_listening = ctx
        .agy_background
        .as_ref()
        .is_some_and(AgyBackgroundStatus::is_listening);

    let (hero_color, hero_title, hero_subtitle) = match active_thread {
        Some(thread) => {
            if thread.has_pending_interactions() {
                (
                    theme.signal(SignalPriority::Pending).dot,
                    "待审批".to_string(),
                    format!("{} 项挂起交互等待处理", thread.pending_interactions.len()),
                )
            } else if agy_listening {
                let summary = ctx
                    .agy_background
                    .as_ref()
                    .map(|b| b.summary.clone())
                    .unwrap_or_else(|| "后台监听中".to_string());
                (
                    theme.signal(SignalPriority::Pending).dot,
                    "后台监听中".to_string(),
                    summary,
                )
            } else {
                match &thread.state {
                    ThreadRunState::Running { action_summary } => (
                        theme.signal(SignalPriority::Running).dot,
                        "运行中".to_string(),
                        action_summary.clone(),
                    ),
                    ThreadRunState::NeedsAttention => (
                        theme.signal(SignalPriority::Pending).dot,
                        "待审批".to_string(),
                        "等待用户确认".to_string(),
                    ),
                    ThreadRunState::Completed => (
                        theme.signal(SignalPriority::Success).dot,
                        "已完成".to_string(),
                        format!("最近更新 · {}", thread.updated_label),
                    ),
                    ThreadRunState::Idle => (
                        theme.signal(SignalPriority::Idle).dot,
                        "空闲".to_string(),
                        format!("上次活动 · {}", thread.updated_label),
                    ),
                }
            }
        }
        None => (
            theme.signal(SignalPriority::Idle).dot,
            "新会话草稿".to_string(),
            "选择本地工作区并输入任务以建立会话".to_string(),
        ),
    };

    let session_id_for_copy = ctx.session_id.clone();
    let branch_display = match ctx.branch_base_ref.as_deref() {
        Some(base) if !base.trim().is_empty() => format!("{} (base: {base})", ctx.branch_label),
        _ => ctx.branch_label.clone(),
    };

    div()
        .id("right-panel-session-tab")
        .w_full()
        .flex()
        .flex_col()
        .gap(px(12.))
        // 1. Live session run-state hero block
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.))
                .child(
                    div()
                        .w(px(38.))
                        .h(px(38.))
                        .rounded_full()
                        .bg(hero_color.opacity(0.16))
                        .border_1()
                        .border_color(hero_color.opacity(0.45))
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .child(div().w(px(14.)).h(px(14.)).rounded_full().bg(hero_color)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(16.))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child(hero_title),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .text_color(theme.text_muted)
                                .truncate()
                                .child(hero_subtitle),
                        ),
                ),
        )
        // 2. Current session authentic context card (engine, mode, host, project, branch, ID + copy)
        .child(
            div()
                .id("card-session-context")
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
                                .child("会话上下文"),
                        )
                        .child(
                            div()
                                .px(px(7.))
                                .h(px(24.))
                                .rounded(theme.r_chip)
                                .bg(theme.inset)
                                .border_1()
                                .border_color(theme.line)
                                .flex()
                                .items_center()
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text_muted)
                                        .child(ctx.harness.label()),
                                ),
                        ),
                )
                .when_some(ctx.model_thinking_label.clone(), |card, label| {
                    card.child(info_kv_row(theme, "模型 / 思考", label, true))
                })
                .child(info_kv_row(theme, "执行模式", ctx.execution_mode_label.clone(), false))
                .child(info_kv_row(theme, "主机", ctx.host_label.clone(), true))
                .child(info_kv_row(
                    theme,
                    if ctx.is_remote { "共享项目" } else { "项目" },
                    ctx.project_label.clone(),
                    false,
                ))
                .when_some(ctx.project_subpath.clone(), |card, path| {
                    card.child(info_kv_row(theme, "路径", path, true))
                })
                .child(info_kv_row(theme, "分支", branch_display, true))
                // Session ID row with one-click copy button
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .flex_shrink_0()
                                .child("会话 ID"),
                        )
                        .child(
                            div()
                                .min_w(px(0.))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.))
                                .child(
                                    div()
                                        .min_w(px(0.))
                                        .font(theme.fonts.mono_font.clone())
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text_muted)
                                        .font_features(theme.tabular_nums())
                                        .truncate()
                                        .child(
                                            session_id_for_copy
                                                .clone()
                                                .unwrap_or_else(|| "未建立".to_string()),
                                        ),
                                )
                                .when_some(session_id_for_copy, |row, sid| {
                                    row.child(
                                        crate::theme::with_neutral_focus(
                                            div()
                                                .id("btn-copy-session-id")
                                                .h(px(26.))
                                                .px(px(6.))
                                                .rounded(theme.r_control)
                                                .bg(if session_id_copied {
                                                    theme.good.opacity(0.12)
                                                } else {
                                                    theme.panel
                                                })
                                                .border_1()
                                                .border_color(if session_id_copied {
                                                    theme.good.opacity(0.45)
                                                } else {
                                                    theme.line
                                                })
                                                .cursor_pointer()
                                                .hover(|s| s.bg(theme.hover))
                                                .active(move |s| s.bg(press_bg))
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(3.))
                                                .flex_shrink_0()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.copy_text_to_clipboard(
                                                        "right-session-id".to_string(),
                                                        sid.clone(),
                                                        cx,
                                                    );
                                                }))
                                                .child(
                                                    svg()
                                                        .path(if session_id_copied {
                                                            IconName::Check.path()
                                                        } else {
                                                            IconName::Copy.path()
                                                        })
                                                        .size(px(10.))
                                                        .text_color(if session_id_copied {
                                                            theme.good_ink
                                                        } else {
                                                            theme.text_muted
                                                        }),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(theme.typo.caption_size))
                                                        .text_color(if session_id_copied {
                                                            theme.good_ink
                                                        } else {
                                                            theme.text_muted
                                                        })
                                                        .child(if session_id_copied {
                                                            "已复制"
                                                        } else {
                                                            "复制"
                                                        }),
                                                ),
                                            &fh_copy_sid,
                                            theme,
                                        ),
                                    )
                                }),
                        ),
                )
                .when_some(ctx.native_session_id.clone(), |card, native_id| {
                    card.child(info_kv_row(
                        theme,
                        if ctx.is_remote { "规范 URI" } else { "原生会话" },
                        native_id,
                        true,
                    ))
                })
                .when_some(ctx.native_session_file.clone(), |card, file| {
                    card.child(info_kv_row(theme, "会话文件", file, true))
                })
                .when_some(ctx.fork_summary.clone(), |card, fork| {
                    card.child(info_kv_row(theme, "分叉来源", fork, false))
                }),
        )
        // 3. Parent / Child session hierarchy (clickable navigation for local threads)
        .child(render_session_hierarchy_card(theme, &ctx, cx))
        // 4. Background tasks & subagents list with click-to-jump to transcript tool card
        .child(render_session_background_section(
            theme,
            &ctx,
            agy_background_expanded,
            cx,
        ))
        // 5. P0 Red Line 8: zero fabricated per-session memory; link via cx.defer to SettingsSection::Monitor
        .child(
            crate::theme::with_neutral_focus(
                div()
                    .id("btn-session-open-monitor")
                    .w_full()
                    .px(px(12.))
                    .py(px(10.))
                    .rounded(theme.r_shell)
                    .bg(theme.inset)
                    .border_1()
                    .border_color(theme.line)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover))
                    .active(move |s| s.bg(press_bg))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_settings(Some(SettingsSection::Monitor), cx);
                    }))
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
                            .gap(px(8.))
                            .min_w(px(0.))
                            .child(
                                svg()
                                    .path(IconName::Activity.path())
                                    .size(px(14.))
                                    .flex_shrink_0()
                                    .text_color(theme.text_muted),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.))
                                    .min_w(px(0.))
                                    .child(
                                        div()
                                            .text_size(px(theme.typo.ui_sm_size))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(theme.text)
                                            .child("查看系统监控 ↗"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(theme.text_faint)
                                            .truncate()
                                            .child("全局进程树与内存遥测已移至设置窗口"),
                                    ),
                            ),
                    )
                    .child(
                        svg()
                            .path(IconName::ChevronRight.path())
                            .size(px(13.))
                            .flex_shrink_0()
                            .text_color(theme.text_faint),
                    ),
                &fh_open_monitor,
                theme,
            ),
        )
}

fn render_session_hierarchy_card(
    theme: &GpuiTheme,
    ctx: &RightPanelSessionContext,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let has_links = ctx.parent_thread.is_some() || !ctx.child_threads.is_empty();
    let mut child_rows = Vec::with_capacity(ctx.child_threads.len());
    for (idx, child) in ctx.child_threads.iter().enumerate() {
        child_rows.push(render_hierarchy_row(
            theme,
            SharedString::from(format!("session-child-link-{idx}")),
            "子会话",
            child.clone(),
            cx,
        ));
    }

    div()
        .id("card-session-hierarchy")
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
                        .child("父子会话层级"),
                )
                .when(!ctx.child_threads.is_empty(), |hdr| {
                    hdr.child(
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
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_muted)
                                    .font_features(theme.tabular_nums())
                                    .child(format!("{} 个子会话", ctx.child_threads.len())),
                            ),
                    )
                }),
        )
        .when(!has_links, |card| {
            card.child(
                div()
                    .text_size(px(theme.typo.caption_size))
                    .text_color(theme.text_faint)
                    .child(if ctx.is_remote {
                        "远端单会话视图（无本地父子委派关系）"
                    } else {
                        "独立会话（无关联父/子委派会话）"
                    }),
            )
        })
        .when_some(ctx.parent_thread.clone(), |card, parent| {
            card.child(render_hierarchy_row(
                theme,
                SharedString::from("session-parent-link"),
                "父会话",
                parent,
                cx,
            ))
        })
        .children(child_rows)
}

fn render_hierarchy_row(
    theme: &GpuiTheme,
    id: SharedString,
    role_tag: &'static str,
    item: SessionLinkItem,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement + use<> {
    let tid = item.thread_id.clone();
    let clickable = item.clickable;

    div()
        .id(id)
        .w_full()
        .px(px(8.))
        .py(px(6.))
        .rounded(theme.r_control)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .when(clickable, |row| {
            row.cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .active(|s| s.bg(theme.active))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.select_thread(tid.clone(), None, window, cx);
                }))
        })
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
                .child(
                    div()
                        .px(px(6.))
                        .h(px(24.))
                        .rounded(theme.r_chip)
                        .bg(theme.panel)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .items_center()
                        .flex_shrink_0()
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .child(role_tag),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .truncate()
                        .child(item.title),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.))
                .flex_shrink_0()
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .child(format!("{} · {}", item.harness.label(), item.status_label)),
                )
                .when(clickable, |row| {
                    row.child(
                        svg()
                            .path(IconName::ChevronRight.path())
                            .size(px(11.))
                            .text_color(theme.text_faint),
                    )
                }),
        )
}

fn render_session_background_section(
    theme: &GpuiTheme,
    ctx: &RightPanelSessionContext,
    agy_background_expanded: bool,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    if let Some(ref bg) = ctx.agy_background {
        return render_agy_background_card(theme, Some(bg), agy_background_expanded, cx)
            .into_any_element();
    }

    let run_sig = theme.signal(SignalPriority::Running);
    let running_count = ctx.running_tools.len();

    div()
        .id("card-session-background-tasks")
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
                        .child("后台任务"),
                )
                .child(
                    div()
                        .px(px(6.))
                        .h(px(24.))
                        .rounded(theme.r_chip)
                        .bg(if running_count > 0 {
                            run_sig.bg
                        } else {
                            theme.inset
                        })
                        .flex()
                        .items_center()
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(if running_count > 0 {
                                    run_sig.ink
                                } else {
                                    theme.text_faint
                                })
                                .font_features(theme.tabular_nums())
                                .child(if running_count > 0 {
                                    format!("{running_count} 项运行中")
                                } else {
                                    "空闲".to_string()
                                }),
                        ),
                ),
        )
        .when(running_count == 0, |card| {
            card.child(
                div()
                    .text_size(px(theme.typo.caption_size))
                    .text_color(theme.text_faint)
                    .child("当前会话无运行中的后台任务或子代理"),
            )
        })
        .children(ctx.running_tools.iter().enumerate().map(|(idx, item)| {
            let jump_id = item.tool_item_id.clone();
            div()
                .id(SharedString::from(format!("session-running-tool-{idx}")))
                .cursor_pointer()
                .rounded(theme.r_control)
                .px(px(8.))
                .py(px(6.))
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line)
                .hover(|s| s.bg(theme.hover))
                .active(|s| s.bg(theme.active))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.jump_to_transcript_tool_item(jump_id.clone(), cx);
                }))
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
                        .child(
                            svg()
                                .path(IconName::Terminal.path())
                                .size(px(11.))
                                .flex_shrink_0()
                                .text_color(run_sig.ink),
                        )
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .flex_shrink_0()
                                .child(item.tool_name.clone()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_muted)
                                .truncate()
                                .child(item.summary.clone()),
                        ),
                )
                .child(
                    svg()
                        .path(IconName::ChevronRight.path())
                        .size(px(11.))
                        .flex_shrink_0()
                        .text_color(theme.text_faint),
                )
        }))
        .into_any_element()
}

fn changes(
    theme: &GpuiTheme,
    p: &RightPanelRenderProps<'_>,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let state = &p.files.panel;
    let store = p.store;
    let active = store.active_display_thread();
    let remote = store.active_remote_thread.is_some();
    let confirmed = state.confirmed || remote;
    let count = active.map_or(0, |t| t.confirmed_diff_totals().0);
    let git = state.snapshot.as_ref().and_then(|s| s.as_ref().ok());
    let subtitle = if remote {
        "远端会话 · 不读取本机工作树".into()
    } else if let Some(g) = git {
        format!(
            "基准 {} · {}",
            g.base.chars().take(10).collect::<String>(),
            g.root
        )
    } else {
        state
            .dir
            .clone()
            .unwrap_or_else(|| "未选择本地工作区".into())
    };
    let mut root =
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header(theme, "改动".into(), subtitle, cx));
    let mut tabs = div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .px(px(12.))
        .py(px(8.))
        .gap(px(4.))
        .child(
            action(theme, "confirmed", format!("本回合已确认 {count}"))
                .when(confirmed, |b| b.bg(theme.raised))
                .on_click(cx.listener(|this, _, _, cx| this.show_changes(true, cx))),
        );
    if !remote {
        let selected = state.row.clone();
        tabs = tabs
            .child(
                action(theme, "git-status", "Worktree")
                    .when(!confirmed, |b| b.bg(theme.raised))
                    .on_click(cx.listener(|this, _, _, cx| this.show_changes(false, cx))),
            )
            .child(div().flex_1())
            .child(action(theme, "refresh-git", "刷新").on_click(cx.listener(
                move |this, _, _, cx| {
                    this.refresh_git(selected.clone(), cx);
                    cx.notify();
                },
            )));
    }
    root = root.child(tabs);
    if confirmed {
        return root
            .child(scroll("confirmed-files").child(render_changes_tab(
                theme,
                active,
                p.collapsed_diff_files,
                p.shell.clone(),
            )))
            .into_any_element();
    }
    let mut body = scroll(if state.row.is_some() {
        "worktree-patch"
    } else {
        "worktree-files"
    })
    .gap(px(4.));
    let draft = store.draft_annotations_for(store.active_thread_id.as_deref());
    let editor = store
        .active_thread_id
        .as_ref()
        .and_then(|id| state.editors.get(id));
    for (i, ann) in draft.iter().enumerate() {
        let Some(anchor) = DiffAnchor::decode(ann).filter(|a| a.stale) else {
            continue;
        };
        let current = state.current_lines.get(&ann.id).and_then(Option::as_ref);
        let remove = ann.id.clone();
        let thread = anchor.thread.clone();
        let mut warning = card(theme)
            .child(div().text_color(theme.caution).child("已过期 · 对照原行"))
            .child(anchor.label())
            .child(format!("原行  {}", anchor.original))
            .child(format!(
                "当前  {}",
                current.map_or("行已移除或无法读取", |v| v.original.as_str())
            ))
            .child(ann.note.clone());
        if let Some(next) = current.cloned() {
            let id = ann.id.clone();
            warning = warning.child(
                action(theme, format!("rebind-{i}"), "重新绑定到当前行")
                    .on_click(cx.listener(move |this, _, _, cx| this.rebind_diff(&id, &next, cx))),
            );
        }
        body = body.child(
            warning.child(
                action(theme, format!("remove-stale-{i}"), "移除")
                    .text_color(theme.bad)
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.remove_diff(&thread, &remove, cx)),
                    ),
            ),
        );
    }
    if state.row.is_some() {
        body = body.child(
            action(theme, "back-to-status", "← 返回文件列表")
                .flex_shrink_0()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.refresh_git(None, cx);
                    cx.notify();
                })),
        );
    }
    let Some(git) = git else {
        let msg = match &state.snapshot {
            Some(Err(e)) => format!("无法读取 Git 状态\n{e}"),
            _ if state.dir.is_none() => "请先选择本地工作区".into(),
            _ => "正在读取 Git 状态…".into(),
        };
        return root.child(body.child(msg)).into_any_element();
    };
    let mut editor_shown = false;
    if let Some(patch) = &git.patch {
        match patch {
            Err(e) => body = body.child(e.clone()),
            Ok(file) => {
                body = body.child(
                    div()
                        .flex_shrink_0()
                        .child(file.path.clone())
                        .child(render_diff_stat_pair(theme, file.additions, file.deletions)),
                );
                let group = state.row.as_ref().unwrap().group;
                let thread = store
                    .active_thread_id
                    .as_deref()
                    .filter(|_| !store.is_viewing_archived_thread());
                let mut index = 0;
                'hunks: for hunk in &file.hunks {
                    body = body.child(
                        div()
                            .flex_shrink_0()
                            .text_color(theme.text_muted)
                            .child(hunk.header.clone()),
                    );
                    for line in &hunk.lines {
                        if index == 300 + state.extra_lines {
                            body = body.child(
                                action(theme, "more-diff", "继续显示 300 行")
                                    .flex_shrink_0()
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.more_diff_lines(cx)),
                                    ),
                            );
                            break 'hunks;
                        }
                        index += 1;
                        let (sign, ink) = match line.kind {
                            DiffLineKind::Added => ("+", theme.good),
                            DiffLineKind::Removed => ("−", theme.bad),
                            DiffLineKind::Context => (" ", theme.text_muted),
                        };
                        let mut row = div()
                            .flex()
                            .items_start()
                            .flex_shrink_0()
                            .min_h(px(22.))
                            .line_height(px(22.))
                            .font(theme.fonts.mono_font.clone())
                            .when(line.kind != DiffLineKind::Context, |row| {
                                row.bg(ink.opacity(if theme.mode == ThemeMode::Dark {
                                    0.15
                                } else {
                                    0.09
                                }))
                            });
                        let mut inline = None;
                        for (old, n) in [(true, line.old_line), (false, line.new_line)] {
                            let mut gutter = div()
                                .w(px(46.))
                                .h(px(22.))
                                .flex_shrink_0()
                                .text_color(theme.text_muted);
                            if let (Some(thread), Some(number)) = (thread, n) {
                                let anchor = DiffAnchor {
                                    thread: thread.into(),
                                    root: git.root.clone(),
                                    path: file.path.clone(),
                                    base: git.base.clone(),
                                    group,
                                    old,
                                    number,
                                    original: line.content.clone(),
                                    stale: false,
                                };
                                let marked = draft
                                    .iter()
                                    .any(|a| DiffAnchor::decode(a).as_ref() == Some(&anchor));
                                if let Some((editing, input)) = editor
                                    && editing == &anchor
                                {
                                    inline = Some(diff_editor(theme, editing, input, cx));
                                    editor_shown = true;
                                }
                                let click = anchor.clone();
                                let ring = theme.focus_ring_shadow();
                                gutter = gutter.child(
                                    div()
                                        .id(SharedString::from(format!("line-{index}-{old}")))
                                        .focusable()
                                        .tab_stop(true)
                                        .focus_visible(move |s| s.shadow(vec![ring]))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.active).text_color(theme.brand))
                                        .child(format!(
                                            "{}{number}",
                                            if marked { "●" } else { "+" }
                                        ))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.edit_diff(click.clone(), window, cx)
                                        }))
                                        .on_key_down(cx.listener(
                                            move |this, e: &gpui::KeyDownEvent, window, cx| {
                                                if e.keystroke.key == "enter" {
                                                    cx.stop_propagation();
                                                    this.edit_diff(anchor.clone(), window, cx);
                                                }
                                            },
                                        )),
                                );
                            } else if let Some(number) = n {
                                gutter = gutter.child(number.to_string());
                            }
                            row = row.child(gutter);
                        }
                        body = body.child(
                            row.child(div().w(px(16.)).flex_shrink_0().text_color(ink).child(sign))
                                .child(
                                    div()
                                        .min_w(px(0.))
                                        .flex_1()
                                        .text_color(theme.text)
                                        .child(line.content.clone()),
                                ),
                        );
                        if let Some(editor) = inline {
                            body = body.child(editor);
                        }
                    }
                }
            }
        }
    } else {
        if git.rows.is_empty() {
            body = body.child("工作树干净");
        }
        for group in GitGroup::ALL {
            let rows: Vec<_> = git.rows.iter().filter(|r| r.group == group).collect();
            body = body.child(
                div()
                    .flex_shrink_0()
                    .pt(px(10.))
                    .text_color(theme.text_muted)
                    .child(format!("{}  {}", group.label(), rows.len())),
            );
            for (i, r) in rows.into_iter().enumerate() {
                let row = r.clone();
                body = body.child(
                    action(
                        theme,
                        format!("git-{}-{i}", group.label()),
                        format!("{}    {}", row.status, row.path),
                    )
                    .flex_shrink_0()
                    .h(px(32.))
                    .when(group == GitGroup::Conflict, |el| el.text_color(theme.bad))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.refresh_git(Some(row.clone()), cx);
                        cx.notify();
                    })),
                );
            }
        }
    }
    if !editor_shown
        && let Some((line, input)) = editor
        && store.active_thread_id.as_ref() == Some(&line.thread)
    {
        root = root.child(diff_editor(theme, line, input, cx));
    }
    root.child(body).into_any_element()
}

fn diff_editor(
    theme: &GpuiTheme,
    line: &DiffAnchor,
    input: &Entity<TextareaState>,
    cx: &mut Context<WorkbenchShell>,
) -> gpui::Div {
    card(theme)
        .child(format!("{} → 父会话", line.label()))
        .child(Textarea::new(input).text_size(px(theme.typo.ui_size)))
        .child(
            div()
                .flex()
                .justify_end()
                .gap(px(8.))
                .child(
                    action(theme, "cancel-line", "取消")
                        .on_click(cx.listener(|this, _, _, cx| this.finish_diff(false, cx))),
                )
                .child(
                    action(theme, "save-line", "保存到父草稿")
                        .bg(theme.text)
                        .text_color(theme.panel)
                        .hover(|s| s.bg(theme.text_muted))
                        .active(|s| s.bg(theme.text_muted))
                        .on_click(cx.listener(|this, _, _, cx| this.finish_diff(true, cx))),
                ),
        )
}

fn render_changes_tab(
    theme: &GpuiTheme,
    active_thread: Option<&ThreadSummary>,
    collapsed_diff_files: &BTreeSet<String>,
    shell: WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let confirmed_files = active_thread
        .map(ThreadSummary::confirmed_file_changes)
        .unwrap_or_default();
    let total_add: usize = confirmed_files.iter().map(|f| f.additions).sum();
    let total_del: usize = confirmed_files.iter().map(|f| f.deletions).sum();

    div()
        .w_full()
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
                        .font_features(theme.tabular_nums())
                        .child(if confirmed_files.is_empty() {
                            "本回合已确认改动".to_string()
                        } else {
                            format!("本回合已确认改动（{} 个文件）", confirmed_files.len())
                        }),
                )
                .when(!confirmed_files.is_empty(), |row| {
                    row.child(render_diff_stat_pair(theme, total_add, total_del))
                }),
        )
        .when(confirmed_files.is_empty(), |col| {
            col.child(
                div()
                    .w_full()
                    .px(px(14.))
                    .py(px(26.))
                    .rounded(theme.r_shell)
                    .bg(theme.inset)
                    .border_1()
                    .border_color(theme.line)
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .w(px(34.))
                            .h(px(34.))
                            .rounded(theme.r_control)
                            .bg(theme.raised)
                            .border_1()
                            .border_color(theme.line)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                svg()
                                    .path(IconName::FileDiff.path())
                                    .size(px(16.))
                                    .text_color(theme.text_faint),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(theme.typo.ui_sm_size))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text_muted)
                            .child("当前会话暂无已确认改动"),
                    )
                    .child(
                        div()
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_faint)
                            .child("仅展示已成功确认的文件路径、差异与增删统计"),
                    ),
            )
        })
        .children(confirmed_files.iter().enumerate().map(|(ix, file)| {
            let collapsed = collapsed_diff_files.contains(&file.path);
            let thread_scope = active_thread.map_or("active", |t| t.id.as_str());
            let full_key = crate::layout::diff_full_expand_key(thread_scope, &file.path);
            let show_all_lines = collapsed_diff_files.contains(&full_key);
            render_unified_diff_file(
                theme,
                SharedString::from(format!("right-diff-file-{ix}")),
                file,
                collapsed,
                Some((shell.clone(), file.path.clone())),
                true,
                show_all_lines,
                Some((shell.clone(), full_key)),
            )
        }))
}

fn render_agy_background_card(
    theme: &GpuiTheme,
    status: Option<&AgyBackgroundStatus>,
    expanded: bool,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let detached = status.map_or(0, |s| s.detached_task_count);
    let subagents = status.map_or(0, |s| s.running_subagent_count);
    let tasks = status.map(|s| s.tasks.as_slice()).unwrap_or(&[]);
    let subagent_items = status.map(|s| s.subagents.as_slice()).unwrap_or(&[]);
    let detail_count = tasks.len() + subagent_items.len();
    let wake_observing = status.is_some_and(|s| s.wake_observing);
    let native_code = status
        .map(|s| s.native_status.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown");
    let keepalive = status.is_some_and(|s| s.keepalive_active);
    let (badge_sig, badge_text) = if status.is_some_and(AgyBackgroundStatus::is_listening) {
        (theme.signal(SignalPriority::Pending), "后台监听中")
    } else if keepalive {
        (theme.signal(SignalPriority::Pending), "状态未知保活")
    } else if status.is_some() {
        (theme.signal(SignalPriority::Success), "已结清")
    } else {
        (theme.signal(SignalPriority::Idle), "未建立会话")
    };
    let run_sig = theme.signal(SignalPriority::Running);
    let native_label = match native_code {
        "idle" => "IDLE（可回收）",
        "running" => "RUNNING（保活）",
        _ => "UNKNOWN（强制保活）",
    };
    let show_items = detail_count > 0 || expanded;
    let toggle_icon = if show_items {
        IconName::ChevronDown
    } else {
        IconName::ChevronRight
    };

    div()
        .id("right-panel-agy-background-card")
        .rounded(theme.r_shell)
        .bg(theme.raised)
        .border_1()
        .border_color(if keepalive {
            badge_sig.border
        } else {
            theme.line
        })
        .p(px(12.))
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .id("btn-toggle-agy-background-card")
                .cursor_pointer()
                .rounded(theme.r_control)
                .px(px(2.))
                .py(px(1.))
                .hover(|s| s.bg(theme.hover))
                .active(|s| s.bg(theme.active))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_agy_background_card_expanded(cx);
                }))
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
                        .gap(px(5.))
                        .min_w(px(0.))
                        .child(
                            svg()
                                .path(toggle_icon.path())
                                .size(px(12.))
                                .flex_shrink_0()
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .truncate()
                                .child("后台任务与子代理"),
                        ),
                )
                .child(
                    div()
                        .px(px(6.))
                        .h(px(24.))
                        .rounded(theme.r_chip)
                        .bg(badge_sig.bg)
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(badge_sig.ink)
                                .child(badge_text),
                        ),
                ),
        )
        .child(info_kv_row(
            theme,
            "脱离后台任务",
            format!("{detached} 个"),
            true,
        ))
        .child(info_kv_row(
            theme,
            "运行中子代理",
            format!("{subagents} 个"),
            true,
        ))
        .when(show_items, |card| {
            card.child(
                div()
                    .id("right-panel-agy-background-list")
                    .rounded(theme.r_control)
                    .bg(theme.inset)
                    .border_1()
                    .border_color(theme.line)
                    .p(px(8.))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .when(detail_count == 0, |list| {
                        list.child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .child("当前无运行中的脱离后台任务或原生子代理"),
                        )
                    })
                    .children(tasks.iter().enumerate().map(|(idx, task)| {
                        let jump_id = task.tool_item_id.clone();
                        div()
                            .id(SharedString::from(format!("agy-bg-task-{idx}")))
                            .cursor_pointer()
                            .rounded(theme.r_control)
                            .px(px(7.))
                            .py(px(6.))
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line)
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.jump_to_transcript_tool_item(jump_id.clone(), cx);
                            }))
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(5.))
                                            .min_w(px(0.))
                                            .flex_1()
                                            .child(
                                                svg()
                                                    .path(IconName::Terminal.path())
                                                    .size(px(11.))
                                                    .flex_shrink_0()
                                                    .text_color(run_sig.ink),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(theme.typo.caption_size))
                                                    .font_weight(gpui::FontWeight::MEDIUM)
                                                    .text_color(theme.text)
                                                    .truncate()
                                                    .child(task.summary.clone()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(4.))
                                            .flex_shrink_0()
                                            .child(
                                                div()
                                                    .px(px(6.))
                                                    .h(px(24.))
                                                    .rounded(theme.r_chip)
                                                    .bg(run_sig.bg)
                                                    .flex()
                                                    .items_center()
                                                    .child(
                                                        div()
                                                            .text_size(px(theme.typo.caption_size))
                                                            .text_color(run_sig.ink)
                                                            .child(task.status.clone()),
                                                    ),
                                            )
                                            .child(
                                                svg()
                                                    .path(IconName::ChevronRight.path())
                                                    .size(px(11.))
                                                    .text_color(theme.text_faint),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .font(theme.fonts.mono_font.clone())
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_faint)
                                    .truncate()
                                    .child(format!("后台任务 · {} · {}", task.tool_name, task.task_id)),
                            )
                    }))
                    .children(subagent_items.iter().enumerate().map(|(idx, sub)| {
                        let jump_id = sub.tool_item_id.clone();
                        let role_label = sub
                            .role
                            .as_deref()
                            .filter(|r| !r.trim().is_empty())
                            .map(str::to_string);
                        div()
                            .id(SharedString::from(format!("agy-bg-subagent-{idx}")))
                            .cursor_pointer()
                            .rounded(theme.r_control)
                            .px(px(7.))
                            .py(px(6.))
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line)
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.jump_to_transcript_tool_item(jump_id.clone(), cx);
                            }))
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(5.))
                                            .min_w(px(0.))
                                            .flex_1()
                                            .child(
                                                svg()
                                                    .path(IconName::Bot.path())
                                                    .size(px(11.))
                                                    .flex_shrink_0()
                                                    .text_color(run_sig.ink),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(theme.typo.caption_size))
                                                    .font_weight(gpui::FontWeight::MEDIUM)
                                                    .text_color(theme.text)
                                                    .truncate()
                                                    .child(sub.description.clone()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(4.))
                                            .flex_shrink_0()
                                            .child(
                                                div()
                                                    .px(px(6.))
                                                    .h(px(24.))
                                                    .rounded(theme.r_chip)
                                                    .bg(run_sig.bg)
                                                    .flex()
                                                    .items_center()
                                                    .child(
                                                        div()
                                                            .text_size(px(theme.typo.caption_size))
                                                            .text_color(run_sig.ink)
                                                            .child(sub.status.clone()),
                                                    ),
                                            )
                                            .child(
                                                svg()
                                                    .path(IconName::ChevronRight.path())
                                                    .size(px(11.))
                                                    .text_color(theme.text_faint),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(5.))
                                    .when_some(role_label, |meta, role| {
                                        meta.child(
                                            div()
                                                .px(px(5.))
                                                .h(px(24.))
                                                .rounded(theme.r_chip)
                                                .bg(theme.inset)
                                                .border_1()
                                                .border_color(theme.line)
                                                .flex()
                                                .items_center()
                                                .text_size(px(theme.typo.caption_size))
                                                .text_color(theme.text_muted)
                                                .child(role),
                                        )
                                    })
                                    .child(
                                        div()
                                            .font(theme.fonts.mono_font.clone())
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(theme.text_faint)
                                            .truncate()
                                            .child(format!("agy 子代理 · {}", sub.subagent_id)),
                                    ),
                            )
                    })),
            )
        })
        .child(info_kv_row(
            theme,
            "唤醒观察窗口",
            if wake_observing {
                "监听中（等待唤醒回复）".to_string()
            } else {
                "已结清".to_string()
            },
            false,
        ))
        .child(info_kv_row(
            theme,
            "原生会话状态",
            native_label.to_string(),
            true,
        ))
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
                .text_size(px(theme.typo.caption_size))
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
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_muted)
                .truncate()
                .child(value),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_core::model::{
        AgyBackgroundSubagentItem, AgyBackgroundTaskItem, ActiveRemoteThreadState,
        PendingInteractionRef, ThreadWorktreeInfo,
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
        let request = requests(&store).into_iter()
            .find(|r| r.key.interaction == "req-approve-patch-window").unwrap();
        let k = request.key;
        assert!(!panel.detail(&store, &k).unwrap().diff_files.is_empty());
        assert!(store.resolve_approval(&k.thread, &k.interaction, false, Some("先跑测试".into())));
        assert!(!k.pending(&store));
        assert!(!store.resolve_approval(&k.thread, &k.interaction, true, None));
        let thread = store.threads.iter().find(|t| t.id == k.thread).unwrap();
        assert!(thread.transcript.iter().any(|item| matches!(item,
            TranscriptItem::Interaction { card, .. } if card.id == k.interaction &&
            matches!(&card.resolution, Some(InteractionResolution::Rejected { note: Some(n) }) if n == "先跑测试")
        )));
        assert!(thread.pending_interactions.iter().any(|r| r.id != k.interaction));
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
    fn v4_20_session_context_builds_local_hierarchy_worktree_and_background_without_memory_telemetry() {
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
}
