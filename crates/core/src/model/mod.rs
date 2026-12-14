//! Pure, GPUI-free domain model for left-sidebar navigation, filtering,
//! inbox pending-interaction focus, workspace switching, empty-state thread creation,
//! and virtualized conversation transcripts.

pub mod transcript;

use std::collections::BTreeMap;

use crate::theme::ToolCategory;

pub use transcript::{
    DEFAULT_STREAM_FLUSH_INTERVAL_MS, DEFAULT_STREAM_MAX_BUFFERED_BYTES, HighlightSpan,
    InlineStyleKind, MarkdownBlock, MarkdownListItem, ScrollAnchorState, ScrollCommand,
    SelectionBlockKey, StreamBatchFlush, StreamDeltaBatcher, StyledRange, TranscriptItem,
    TranscriptSelection, find_interaction_item_index, merge_highlight_spans, parse_inline_spans,
    parse_markdown_blocks, snap_to_char_boundary, word_range_at,
};

/// Supported local agent harnesses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HarnessKind {
    #[default]
    Codex,
    Pi,
    Agy,
}

impl HarnessKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Pi => "Pi",
            Self::Agy => "agy",
        }
    }
}

/// Active bottom capsule navigation tab in the left sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SidebarNavTab {
    #[default]
    Threads,
    Projects,
}

impl SidebarNavTab {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Threads => "线程",
            Self::Projects => "项目",
        }
    }
}

/// A local directory workspace grouping related threads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceProject {
    pub id: String,
    pub name: String,
    pub path: String,
    pub short_badge: String,
    pub last_active_label: String,
}

impl WorkspaceProject {
    pub fn from_local_path(id: impl Into<String>, path: &str) -> Self {
        let normalized = path.trim().trim_end_matches(['\\', '/']);
        let name = normalized
            .rsplit(['\\', '/'])
            .find(|seg| !seg.is_empty())
            .unwrap_or("workspace")
            .to_string();
        let short_badge = name
            .chars()
            .find(|c| c.is_alphanumeric())
            .map(|c| c.to_ascii_uppercase().to_string())
            .unwrap_or_else(|| "W".to_string());

        Self {
            id: id.into(),
            name,
            path: normalized.to_string(),
            short_badge,
            last_active_label: "刚刚".to_string(),
        }
    }
}

/// Kind of blocking server-initiated interaction requiring user attention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingInteractionKind {
    Approval,
    Question,
}

impl PendingInteractionKind {
    pub const fn badge(self) -> &'static str {
        match self {
            Self::Approval => "待审批",
            Self::Question => "待提问",
        }
    }
}

/// Reference to a pending approval or structured question card inside a thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingInteractionRef {
    pub id: String,
    pub kind: PendingInteractionKind,
    pub summary: String,
}

/// High-level execution state shown on a thread row and header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadRunState {
    Idle,
    Running { action_summary: String },
    NeedsAttention,
    Completed,
}

impl ThreadRunState {
    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running { .. })
    }

    pub fn running_summary(&self) -> Option<&str> {
        match self {
            Self::Running { action_summary } => Some(action_summary.as_str()),
            _ => None,
        }
    }
}

/// Outcome of committing a coalesced [`StreamBatchFlush`] into a thread's transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamApplyResult {
    /// Updated an existing assistant message in place (remeasure `index..index + 1`).
    UpdatedExisting { index: usize },
    /// Appended a brand-new assistant message at the end of the transcript (splice at `index`).
    AppendedNew { index: usize },
}

/// Summary and virtualized transcript state for one conversation thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadSummary {
    pub id: String,
    pub workspace_id: String,
    pub title: String,
    pub harness: HarnessKind,
    pub state: ThreadRunState,
    pub updated_label: String,
    pub pending_interactions: Vec<PendingInteractionRef>,
    pub transcript: Vec<TranscriptItem>,
    /// Older transcript pages stored oldest-first; `.pop()` yields the page immediately preceding
    /// `transcript[0]` for upward history pagination without jumping scroll position.
    pub archived_history_pages: Vec<Vec<TranscriptItem>>,
}

impl ThreadSummary {
    pub fn has_pending_interactions(&self) -> bool {
        !self.pending_interactions.is_empty()
    }

    pub fn first_pending_interaction(&self) -> Option<&PendingInteractionRef> {
        self.pending_interactions.first()
    }

    pub fn has_more_history(&self) -> bool {
        !self.archived_history_pages.is_empty()
    }

    pub fn archived_history_page_count(&self) -> usize {
        self.archived_history_pages.len()
    }

    pub fn find_interaction_index(&self, interaction_id: &str) -> Option<usize> {
        find_interaction_item_index(&self.transcript, interaction_id)
    }

    /// Concise secondary line rendered under the thread title in the sidebar tree.
    pub fn sidebar_subtitle(&self) -> &str {
        if let Some(pending) = self.first_pending_interaction() {
            return pending.summary.as_str();
        }
        if let Some(action) = self.state.running_summary() {
            return action;
        }
        self.updated_label.as_str()
    }
}

/// Sidebar filter state combining real-time title search and inbox-only toggle.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SidebarFilter {
    pub search_query: String,
    pub inbox_only: bool,
}

impl SidebarFilter {
    pub fn is_active(&self) -> bool {
        self.inbox_only || !self.search_query.trim().is_empty()
    }

    pub fn matches_thread(&self, thread: &ThreadSummary) -> bool {
        if self.inbox_only && !thread.has_pending_interactions() {
            return false;
        }
        let query = self.search_query.trim();
        if query.is_empty() {
            return true;
        }
        let needle = query.to_lowercase();
        thread.title.to_lowercase().contains(&needle)
    }
}

/// Filtered threads grouped under their local workspace directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceThreadGroup<'a> {
    pub workspace: &'a WorkspaceProject,
    pub threads: Vec<&'a ThreadSummary>,
}

/// Pure UI-agnostic workbench navigation and thread store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkbenchStore {
    pub workspaces: Vec<WorkspaceProject>,
    pub threads: Vec<ThreadSummary>,
    pub active_workspace_id: String,
    /// `None` represents the centered empty state; `Some(id)` opens that thread page.
    pub active_thread_id: Option<String>,
    /// Recorded when jumping from the sidebar inbox so the virtual list reveals & highlights the card.
    pub focused_interaction_id: Option<String>,
    pub nav_tab: SidebarNavTab,
    pub filter: SidebarFilter,
    drafts: BTreeMap<Option<String>, String>,
    next_thread_seq: u64,
    next_workspace_seq: u64,
}

impl WorkbenchStore {
    /// Constructs built-in M0 replay data covering multiple local directories,
    /// multi-turn Markdown transcripts with fenced code blocks & history pages,
    /// running threads with live action summaries, pending approval/question inbox items,
    /// and completed threads.
    pub fn with_demo_data() -> Self {
        let workspaces = vec![
            WorkspaceProject {
                id: "ws-workbench".into(),
                name: "gpui-harness-workbench".into(),
                path: r"D:\WorkSpace\Everything\gpui-harness-workbench".into(),
                short_badge: "G".into(),
                last_active_label: "刚刚".into(),
            },
            WorkspaceProject {
                id: "ws-codex-lab".into(),
                name: "codex-protocol-lab".into(),
                path: r"D:\WorkSpace\Everything\codex-protocol-lab".into(),
                short_badge: "C".into(),
                last_active_label: "14 分钟前".into(),
            },
            WorkspaceProject {
                id: "ws-ime-sandbox".into(),
                name: "windows-ime-sandbox".into(),
                path: r"D:\WorkSpace\Everything\windows-ime-sandbox".into(),
                short_badge: "W".into(),
                last_active_label: "2 小时前".into(),
            },
        ];

        let approval_ref = PendingInteractionRef {
            id: "req-approve-cargo-test".into(),
            kind: PendingInteractionKind::Approval,
            summary: "批准执行 cargo test --workspace --nocapture".into(),
        };
        let question_ref = PendingInteractionRef {
            id: "req-ask-chrome-fallback".into(),
            kind: PendingInteractionKind::Question,
            summary: "确认 125% DPI 下是否保留无边框自绘标题栏".into(),
        };

        let threads = vec![
            ThreadSummary {
                id: "thr-m0-layout".into(),
                workspace_id: "ws-workbench".into(),
                title: "M0 虚拟化转录、流式批处理与选区复制".into(),
                harness: HarnessKind::Codex,
                state: ThreadRunState::Running {
                    action_summary: "运行 cargo test -p workbench-core 校验虚拟列表与锚点不变量".into(),
                },
                updated_label: "刚刚".into(),
                pending_interactions: Vec::new(),
                archived_history_pages: vec![
                    vec![
                        TranscriptItem::user(
                            "msg-hist-0a",
                            "先把 Oryn v0.2.7 D 稿的深浅青碧令牌与 0.70 圆角回退表固化到 core crate。",
                            "13:20",
                        ),
                        TranscriptItem::assistant(
                            "msg-hist-0b",
                            "已完成 `workbench_core::theme` 全量令牌表与 WCAG AA 对比度单测：\n\n- `--tint-h = 235°`，`--accent-h = 205°` 青碧主题深浅双极性对齐\n- `r-xl = 22 DIP` 纸面、`r-lg = 13 DIP` 工具卡与代码块、`r-md = 8 DIP` 控件圆角",
                            "13:22",
                            false,
                        ),
                    ],
                    vec![
                        TranscriptItem::user(
                            "msg-hist-1a",
                            "核对左栏搜索、收件箱过滤和中栏空态首次发送落位，避免切换线程丢草稿。",
                            "13:45",
                        ),
                        TranscriptItem::tool_placeholder(
                            "tool-hist-1",
                            ToolCategory::Read,
                            "read",
                            "读取 crates/core/src/model/mod.rs 核对草稿映射",
                            "已完成",
                            Some("815 行".into()),
                            true,
                        ),
                        TranscriptItem::assistant(
                            "msg-hist-1b",
                            "已按 `Option<ThreadId>` 分桶保存空态与各线程草稿，发送首条任务后自动切换至激活线程并同步清空空态草稿。",
                            "13:48",
                            false,
                        ),
                    ],
                ],
                transcript: vec![
                    TranscriptItem::user(
                        "msg-1",
                        "落地 M0-06 与 M0-07：用 GPUI 变高虚拟列表渲染转录区，加上批量流式合并、阅读锚点/回到底部浮钮，以及分段划选、代码块复制与整条复制。",
                        "14:06",
                    ),
                    TranscriptItem::tool_placeholder(
                        "tool-1",
                        ToolCategory::Read,
                        "read",
                        "读取 gpui::list / ListState 变高虚拟化与 TextLayout 命中测试接口",
                        "已完成",
                        Some("42 行".into()),
                        true,
                    ),
                    TranscriptItem::assistant(
                        "msg-2",
                        "## 转录虚拟化与锚点方案\n\n已确认 `gpui::list` + `ListState` 原生支持按可见区与 overdraw 窗口按需测量变高行，正文采用 Oryn 的 **14.5 DIP / 1.7 行高** 连续无框排版。\n\n> 向上滚离底部后立即切换为 `ScrollAnchorState::Detached`，新增流式增量与向上历史分页均严守原阅读位置，绝不跳回顶部或底部。\n\n- 使用 `StreamDeltaBatcher` 按 `32ms` 时间窗或 `256B` 阈值合并高频 token，避免每 token 触发整列表重排\n- 使用稳定 `(item_id, block_id)` 作为选区锚点，流式追加尾块或前插旧历史时既有选区不被冲毁\n- 页头 48 DIP 面包屑已补加 `.overflow_hidden()` 防止极窄窗横向挤压",
                        "14:07",
                        false,
                    ),
                    TranscriptItem::tool_placeholder(
                        "tool-2",
                        ToolCategory::Edit,
                        "edit",
                        "新增 crates/core/src/model/transcript.rs 核心解析器、批处理器与选区状态机",
                        "已完成",
                        Some("+540 -0".into()),
                        true,
                    ),
                    TranscriptItem::assistant(
                        "msg-3",
                        "下面是 `StreamDeltaBatcher` 与 `ScrollAnchorState` 的核心协作片段，可直接划选代码块内任意行或点击右上角一键复制：\n\n```rust\npub fn commit_batched_delta(\n    store: &mut WorkbenchStore,\n    batcher: &mut StreamDeltaBatcher,\n    anchor: &ScrollAnchorState,\n    now_ms: u64,\n) -> Option<ScrollCommand> {\n    let batch = batcher.poll_flush(now_ms)?;\n    store.apply_stream_batch(&batch)?;\n    // 仅处于 AtBottom 时自动贴底；用户上滚阅读时保持锁定\n    Some(anchor.on_tail_appended())\n}\n```\n\n1. 在历史消息段或代码块中拖拽鼠标即可精确划选 UTF-8 中英文，按 `Ctrl+C` 无损写入 Windows 剪贴板\n2. 聚焦底部输入框或左栏搜索框时 `Ctrl+C` 交还输入框本身，零焦点冲突",
                        "14:09",
                        false,
                    ),
                    TranscriptItem::user(
                        "msg-4",
                        "再确认一下流式未闭合代码块和向上加载历史分页的边界表现，顺便把验证命令列出来。",
                        "14:11",
                    ),
                    TranscriptItem::tool_placeholder(
                        "tool-3",
                        ToolCategory::Exec,
                        "bash",
                        "cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings",
                        "执行中",
                        None,
                        false,
                    ),
                    TranscriptItem::assistant(
                        "msg-5",
                        "未闭合围栏代码块会在到达流尾时安全产出 `CodeBlock { closed: false }`，保留原有缩进与换行，不破坏前置已闭合段落与选区索引。\n\n```powershell\ncargo test --workspace\ncargo clippy --workspace --all-targets -- -D warnings\ncargo build --release --bin workbench\n```\n\n向上滚至列表顶部后可点击「加载更早历史」分批前插旧记录，系统会自动按 `anchor_item_id` 补偿 `ListOffset`。",
                        "14:12",
                        false,
                    ),
                ],
            },
            ThreadSummary {
                id: "thr-approval-exec".into(),
                workspace_id: "ws-workbench".into(),
                title: "验收三栏布局与右栏拖拽上限修复".into(),
                harness: HarnessKind::Codex,
                state: ThreadRunState::NeedsAttention,
                updated_label: "3 分钟前".into(),
                pending_interactions: vec![approval_ref.clone()],
                archived_history_pages: Vec::new(),
                transcript: vec![
                    TranscriptItem::user(
                        "msg-app-1",
                        "修掉右栏左拖过界后的回撤死区，并跑一遍全工作区测试确认无回归。",
                        "14:01",
                    ),
                    TranscriptItem::tool_placeholder(
                        "tool-app-1",
                        ToolCategory::Edit,
                        "edit",
                        "更新 crates/core/src/layout.rs 中的 drag_right_panel_width 钳制逻辑",
                        "已完成",
                        Some("+18 -4".into()),
                        true,
                    ),
                    TranscriptItem::assistant(
                        "msg-app-2",
                        "已将拖拽时的 `right_panel_desired_width` 钳制到 `compute_layout` 的实际可用最大右栏宽度，避免继续向左拖出死区：\n\n```rust\nlet max_avail = max_right_panel_width(viewport_width, self.sidebar_open);\nself.right_panel_desired_width = candidate.clamp(min_avail, max_avail).round();\n```\n\n执行全量测试前需要你的命令审批：",
                        "14:03",
                        false,
                    ),
                    TranscriptItem::interaction_placeholder("int-approve-cargo-test", approval_ref),
                ],
            },
            ThreadSummary {
                id: "thr-completed-tokens".into(),
                workspace_id: "ws-workbench".into(),
                title: "M0 骨架：三栏纸面与深浅青碧令牌".into(),
                harness: HarnessKind::Codex,
                state: ThreadRunState::Completed,
                updated_label: "28 分钟前".into(),
                pending_interactions: Vec::new(),
                archived_history_pages: Vec::new(),
                transcript: vec![
                    TranscriptItem::user(
                        "msg-tok-1",
                        "核对深浅青碧令牌（tint 235° / accent 205°）与 0.70 圆角回退表。",
                        "13:35",
                    ),
                    TranscriptItem::assistant(
                        "msg-tok-2",
                        "已完成全部 28 项 sRGB 令牌与 WCAG AA 对比度单测，三栏 `8 DIP` 缝距及窄窗右栏自动收起已通过验证。",
                        "13:38",
                        false,
                    ),
                ],
            },
            ThreadSummary {
                id: "thr-codex-rpc".into(),
                workspace_id: "ws-codex-lab".into(),
                title: "对齐 app-server 双向审批协议 Schema".into(),
                harness: HarnessKind::Codex,
                state: ThreadRunState::Running {
                    action_summary: "读取 codex app-server generate-json-schema 导出定义".into(),
                },
                updated_label: "14 分钟前".into(),
                pending_interactions: Vec::new(),
                archived_history_pages: Vec::new(),
                transcript: vec![
                    TranscriptItem::user(
                        "msg-rpc-1",
                        "对照本机 codex-cli 0.177 核对全部 10 项 ServerRequest 双向请求字段。",
                        "13:50",
                    ),
                    TranscriptItem::assistant(
                        "msg-rpc-2",
                        "正在对比 `item/commandExecution/requestApproval` 与 `item/tool/requestUserInput` 的请求与响应载荷格式。",
                        "13:52",
                        false,
                    ),
                ],
            },
            ThreadSummary {
                id: "thr-codex-job".into(),
                workspace_id: "ws-codex-lab".into(),
                title: "Windows Job Object 进程树回收校验".into(),
                harness: HarnessKind::Pi,
                state: ThreadRunState::Completed,
                updated_label: "1 小时前".into(),
                pending_interactions: Vec::new(),
                archived_history_pages: Vec::new(),
                transcript: vec![TranscriptItem::assistant(
                    "msg-job-1",
                    "已验证关闭 Job 句柄后子进程树与本地 MCP 进程在 `200ms` 内干净离场。",
                    "12:55",
                    false,
                )],
            },
            ThreadSummary {
                id: "thr-ime-dpi".into(),
                workspace_id: "ws-ime-sandbox".into(),
                title: "微软拼音候选框定位与 125% DPI 标题栏检查".into(),
                harness: HarnessKind::Agy,
                state: ThreadRunState::NeedsAttention,
                updated_label: "2 小时前".into(),
                pending_interactions: vec![question_ref.clone()],
                archived_history_pages: Vec::new(),
                transcript: vec![
                    TranscriptItem::user(
                        "msg-ime-1",
                        "检查 125% 缩放下窗口贴靠和微软拼音回车选字行为。",
                        "11:45",
                    ),
                    TranscriptItem::assistant(
                        "msg-ime-2",
                        "检测到部分第三方窗口管理工具会拦截无边框贴靠，需要你确认默认策略：",
                        "11:48",
                        false,
                    ),
                    TranscriptItem::interaction_placeholder("int-ask-chrome-fallback", question_ref),
                ],
            },
        ];

        Self {
            active_workspace_id: "ws-workbench".into(),
            active_thread_id: Some("thr-m0-layout".into()),
            focused_interaction_id: None,
            nav_tab: SidebarNavTab::Threads,
            filter: SidebarFilter::default(),
            workspaces,
            threads,
            drafts: BTreeMap::new(),
            next_thread_seq: 1,
            next_workspace_seq: 1,
        }
    }

    pub fn active_workspace(&self) -> Option<&WorkspaceProject> {
        self.workspaces
            .iter()
            .find(|w| w.id == self.active_workspace_id)
            .or_else(|| self.workspaces.first())
    }

    pub fn workspace_by_id(&self, id: &str) -> Option<&WorkspaceProject> {
        self.workspaces.iter().find(|w| w.id == id)
    }

    pub fn active_thread(&self) -> Option<&ThreadSummary> {
        let id = self.active_thread_id.as_deref()?;
        self.threads.iter().find(|t| t.id == id)
    }

    pub fn active_thread_mut(&mut self) -> Option<&mut ThreadSummary> {
        let id = self.active_thread_id.clone()?;
        self.threads.iter_mut().find(|t| t.id == id)
    }

    pub fn active_thread_workspace(&self) -> Option<&WorkspaceProject> {
        match self.active_thread() {
            Some(thread) => self.workspace_by_id(&thread.workspace_id),
            None => self.active_workspace(),
        }
    }

    pub fn is_empty_state(&self) -> bool {
        self.active_thread().is_none()
    }

    /// Finds the virtualized list index of `focused_interaction_id` inside the active thread.
    pub fn active_focused_interaction_index(&self) -> Option<usize> {
        let target = self.focused_interaction_id.as_deref()?;
        self.active_thread()?.find_interaction_index(target)
    }

    /// Total count of pending approvals and questions across all threads (drives inbox badge).
    pub fn pending_interaction_count(&self) -> usize {
        self.threads
            .iter()
            .map(|t| t.pending_interactions.len())
            .sum()
    }

    /// Number of threads belonging to a specific workspace.
    pub fn thread_count_for_workspace(&self, workspace_id: &str) -> usize {
        self.threads
            .iter()
            .filter(|t| t.workspace_id == workspace_id)
            .count()
    }

    /// Number of pending interactions belonging to a specific workspace.
    pub fn pending_count_for_workspace(&self, workspace_id: &str) -> usize {
        self.threads
            .iter()
            .filter(|t| t.workspace_id == workspace_id)
            .map(|t| t.pending_interactions.len())
            .sum()
    }

    /// Threads that currently need user attention, honoring the active search query.
    pub fn needs_you_threads(&self) -> Vec<&ThreadSummary> {
        let query = self.filter.search_query.trim().to_lowercase();
        self.threads
            .iter()
            .filter(|t| {
                t.has_pending_interactions()
                    && (query.is_empty() || t.title.to_lowercase().contains(&query))
            })
            .collect()
    }

    /// Groups threads matching `self.filter` under their local workspace directories.
    pub fn filtered_workspace_groups(&self) -> Vec<WorkspaceThreadGroup<'_>> {
        self.workspaces
            .iter()
            .filter_map(|workspace| {
                let threads: Vec<&ThreadSummary> = self
                    .threads
                    .iter()
                    .filter(|t| t.workspace_id == workspace.id && self.filter.matches_thread(t))
                    .collect();
                if threads.is_empty() {
                    None
                } else {
                    Some(WorkspaceThreadGroup { workspace, threads })
                }
            })
            .collect()
    }

    pub fn set_nav_tab(&mut self, tab: SidebarNavTab) {
        self.nav_tab = tab;
    }

    pub fn set_search_query(&mut self, query: impl Into<String>) {
        self.filter.search_query = query.into();
    }

    pub fn toggle_inbox_filter(&mut self) {
        self.filter.inbox_only = !self.filter.inbox_only;
        if self.filter.inbox_only {
            self.nav_tab = SidebarNavTab::Threads;
        }
    }

    pub fn clear_filters(&mut self) {
        self.filter.search_query.clear();
        self.filter.inbox_only = false;
    }

    /// Switches to the centered empty state, optionally targeting a specific workspace.
    pub fn start_new_thread(&mut self, workspace_id: Option<&str>) {
        if let Some(ws_id) = workspace_id
            && self.workspaces.iter().any(|w| w.id == ws_id)
        {
            self.active_workspace_id = ws_id.to_string();
        }
        self.active_thread_id = None;
        self.focused_interaction_id = None;
        self.nav_tab = SidebarNavTab::Threads;
    }

    /// Activates an existing thread and optionally records a pending interaction target
    /// (for inbox jump -> scroll/highlight into the approval or question card).
    pub fn select_thread(&mut self, thread_id: &str, focus_interaction_id: Option<&str>) -> bool {
        let Some(thread) = self.threads.iter().find(|t| t.id == thread_id) else {
            return false;
        };
        let workspace_id = thread.workspace_id.clone();
        let resolved_focus = focus_interaction_id.map(str::to_string).or_else(|| {
            if self.filter.inbox_only {
                thread.first_pending_interaction().map(|p| p.id.clone())
            } else {
                None
            }
        });

        self.active_workspace_id = workspace_id;
        self.active_thread_id = Some(thread_id.to_string());
        self.focused_interaction_id = resolved_focus;
        true
    }

    pub fn select_workspace(&mut self, workspace_id: &str) -> bool {
        if self.workspaces.iter().any(|w| w.id == workspace_id) {
            self.active_workspace_id = workspace_id.to_string();
            true
        } else {
            false
        }
    }

    /// Registers or re-activates a local directory path as a workspace project.
    pub fn open_local_workspace(&mut self, raw_path: &str) -> Option<String> {
        let trimmed = raw_path.trim().trim_end_matches(['\\', '/']);
        if trimmed.is_empty() {
            return None;
        }
        if let Some(existing) = self
            .workspaces
            .iter()
            .find(|w| w.path.eq_ignore_ascii_case(trimmed))
        {
            let id = existing.id.clone();
            self.active_workspace_id = id.clone();
            return Some(id);
        }

        let id = format!("ws-local-{}", self.next_workspace_seq);
        self.next_workspace_seq += 1;
        let project = WorkspaceProject::from_local_path(id.clone(), trimmed);
        self.workspaces.insert(0, project);
        self.active_workspace_id = id.clone();
        Some(id)
    }

    pub fn draft_for(&self, thread_id: Option<&str>) -> &str {
        self.drafts
            .get(&thread_id.map(str::to_string))
            .map(String::as_str)
            .unwrap_or("")
    }

    pub fn set_draft(&mut self, thread_id: Option<&str>, text: String) {
        let key = thread_id.map(str::to_string);
        if text.is_empty() {
            self.drafts.remove(&key);
        } else {
            self.drafts.insert(key, text);
        }
    }

    /// Prepends the next older archived history page into `thread_id`'s transcript.
    ///
    /// Returns the number of prepended items (0 if no older pages remain or thread not found).
    pub fn load_earlier_history(&mut self, thread_id: &str) -> usize {
        let Some(thread) = self.threads.iter_mut().find(|t| t.id == thread_id) else {
            return 0;
        };
        let Some(page) = thread.archived_history_pages.pop() else {
            return 0;
        };
        let count = page.len();
        thread.transcript.splice(0..0, page);
        count
    }

    /// Commits a coalesced [`StreamBatchFlush`] into the target thread's transcript, updating an
    /// existing matching assistant message in place or appending a new streaming assistant message.
    pub fn apply_stream_batch(&mut self, batch: &StreamBatchFlush) -> Option<StreamApplyResult> {
        if batch.delta.is_empty() {
            return None;
        }
        let thread = self.threads.iter_mut().find(|t| t.id == batch.thread_id)?;
        if let Some(index) = thread
            .transcript
            .iter()
            .rposition(|item| item.id() == batch.item_id)
            && thread.transcript[index].append_assistant_delta(&batch.delta)
        {
            thread.updated_label = "刚刚".into();
            return Some(StreamApplyResult::UpdatedExisting { index });
        }

        let index = thread.transcript.len();
        thread.transcript.push(TranscriptItem::assistant(
            batch.item_id.clone(),
            batch.delta.clone(),
            "刚刚",
            true,
        ));
        thread.updated_label = "刚刚".into();
        Some(StreamApplyResult::AppendedNew { index })
    }

    /// Submits a message from either the centered empty-state composer or the bottom dock.
    ///
    /// - From empty state (`active_thread_id == None`): creates and activates a new thread
    ///   in `active_workspace_id` with the submitted user message as its first turn.
    /// - From an existing thread: appends the user message to that thread.
    pub fn submit_message(&mut self, raw_text: &str) -> Option<String> {
        let content = raw_text.trim();
        if content.is_empty() {
            return None;
        }

        if let Some(thread_id) = self.active_thread_id.clone()
            && let Some(thread) = self.threads.iter_mut().find(|t| t.id == thread_id)
        {
            let msg_id = format!("{}-msg-{}", thread.id, thread.transcript.len() + 1);
            thread
                .transcript
                .push(TranscriptItem::user(msg_id, content, "刚刚"));
            thread.updated_label = "刚刚".into();
            if matches!(
                thread.state,
                ThreadRunState::Idle | ThreadRunState::Completed
            ) {
                thread.state = ThreadRunState::Running {
                    action_summary: "已发送，等待 Harness 响应…".into(),
                };
            }
            self.drafts.remove(&Some(thread_id.clone()));
            return Some(thread_id);
        }

        let thread_id = format!("thr-new-{}", self.next_thread_seq);
        self.next_thread_seq += 1;
        let title = derive_thread_title(content);

        let new_thread = ThreadSummary {
            id: thread_id.clone(),
            workspace_id: self.active_workspace_id.clone(),
            title,
            harness: HarnessKind::Codex,
            state: ThreadRunState::Running {
                action_summary: "已创建会话，准备派发给 Codex…".into(),
            },
            updated_label: "刚刚".into(),
            pending_interactions: Vec::new(),
            transcript: vec![TranscriptItem::user(
                format!("{thread_id}-msg-1"),
                content,
                "刚刚",
            )],
            archived_history_pages: Vec::new(),
        };

        self.threads.insert(0, new_thread);
        self.active_thread_id = Some(thread_id.clone());
        self.focused_interaction_id = None;
        // Clear inbox-only filter so the newly created thread is immediately visible in the sidebar.
        self.filter.inbox_only = false;
        self.nav_tab = SidebarNavTab::Threads;
        self.drafts.remove(&None);

        Some(thread_id)
    }
}

fn derive_thread_title(content: &str) -> String {
    let first_line = content
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or(content)
        .trim();
    const MAX_CHARS: usize = 36;
    let mut chars = first_line.chars();
    let truncated: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demo_data_groups_by_local_workspace_and_counts_pending_interactions() {
        let store = WorkbenchStore::with_demo_data();

        assert_eq!(store.workspaces.len(), 3);
        assert_eq!(store.pending_interaction_count(), 2);

        let groups = store.filtered_workspace_groups();
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].workspace.name, "gpui-harness-workbench");
        assert_eq!(groups[0].threads.len(), 3);
        assert_eq!(groups[1].workspace.name, "codex-protocol-lab");
        assert_eq!(groups[1].threads.len(), 2);
        assert_eq!(groups[2].workspace.name, "windows-ime-sandbox");
        assert_eq!(groups[2].threads.len(), 1);
    }

    #[test]
    fn search_query_filters_thread_titles_case_insensitively() {
        let mut store = WorkbenchStore::with_demo_data();
        store.set_search_query("schema");

        let groups = store.filtered_workspace_groups();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].workspace.id, "ws-codex-lab");
        assert_eq!(groups[0].threads.len(), 1);
        assert_eq!(groups[0].threads[0].id, "thr-codex-rpc");

        store.set_search_query("不存在的标题关键字");
        assert!(store.filtered_workspace_groups().is_empty());
    }

    #[test]
    fn inbox_filter_shows_only_pending_threads_and_resolves_focused_interaction_index() {
        let mut store = WorkbenchStore::with_demo_data();
        store.toggle_inbox_filter();
        assert!(store.filter.inbox_only);

        let groups = store.filtered_workspace_groups();
        let visible_ids: Vec<&str> = groups
            .iter()
            .flat_map(|g| g.threads.iter().map(|t| t.id.as_str()))
            .collect();
        assert_eq!(visible_ids, vec!["thr-approval-exec", "thr-ime-dpi"]);

        // Clicking a thread while inbox filter is active automatically focuses its first pending card
        // and resolves its exact virtualized transcript row index.
        assert!(store.select_thread("thr-ime-dpi", None));
        assert_eq!(store.active_thread_id.as_deref(), Some("thr-ime-dpi"));
        assert_eq!(store.active_workspace_id, "ws-ime-sandbox");
        assert_eq!(
            store.focused_interaction_id.as_deref(),
            Some("req-ask-chrome-fallback")
        );
        assert_eq!(store.active_focused_interaction_index(), Some(2));

        // Explicit interaction focus overrides when jumping from the "需要你" section.
        store.toggle_inbox_filter();
        assert!(!store.filter.inbox_only);
        assert!(store.select_thread("thr-approval-exec", Some("req-approve-cargo-test")));
        assert_eq!(
            store.focused_interaction_id.as_deref(),
            Some("req-approve-cargo-test")
        );
        assert_eq!(store.active_focused_interaction_index(), Some(3));
    }

    #[test]
    fn capsule_navigation_switches_between_threads_and_projects_and_opens_workspace() {
        let mut store = WorkbenchStore::with_demo_data();
        assert_eq!(store.nav_tab, SidebarNavTab::Threads);

        store.set_nav_tab(SidebarNavTab::Projects);
        assert_eq!(store.nav_tab, SidebarNavTab::Projects);

        assert!(store.select_workspace("ws-codex-lab"));
        assert_eq!(store.active_workspace_id, "ws-codex-lab");

        let new_ws = store
            .open_local_workspace(r"D:\Projects\my-rust-agent\")
            .expect("valid path registers workspace");
        assert_eq!(store.active_workspace_id, new_ws);
        assert_eq!(store.workspaces[0].name, "my-rust-agent");
        assert_eq!(store.workspaces[0].short_badge, "M");

        // Starting a new thread from a project switches to empty state & Threads tab.
        store.start_new_thread(Some(&new_ws));
        assert!(store.is_empty_state());
        assert_eq!(store.nav_tab, SidebarNavTab::Threads);
    }

    #[test]
    fn empty_state_first_send_creates_and_activates_new_thread_with_user_message() {
        let mut store = WorkbenchStore::with_demo_data();
        store.toggle_inbox_filter();
        store.start_new_thread(Some("ws-codex-lab"));

        assert!(store.is_empty_state());
        assert_eq!(store.submit_message("   \n\t "), None);

        let created_id = store
            .submit_message("实现 Codex app-server 断连后的原生历史核对")
            .expect("non-empty prompt creates thread");

        assert!(!store.is_empty_state());
        assert_eq!(store.active_thread_id.as_deref(), Some(created_id.as_str()));
        assert!(!store.filter.inbox_only);

        let thread = store.active_thread().expect("newly created thread active");
        assert_eq!(thread.workspace_id, "ws-codex-lab");
        assert_eq!(thread.harness, HarnessKind::Codex);
        assert_eq!(thread.transcript.len(), 1);
        assert_eq!(
            thread.transcript[0].copyable_message_text(),
            Some("实现 Codex app-server 断连后的原生历史核对")
        );
    }

    #[test]
    fn store_prepends_archived_history_pages_and_applies_batched_stream_deltas() {
        let mut store = WorkbenchStore::with_demo_data();
        let initial_len = store.active_thread().unwrap().transcript.len();
        let first_id_before = store.active_thread().unwrap().transcript[0].id().to_string();

        // Load one older history page -> prepended at index 0 while preserving prior item IDs.
        let prepended = store.load_earlier_history("thr-m0-layout");
        assert_eq!(prepended, 3);
        let thread = store.active_thread().unwrap();
        assert_eq!(thread.transcript.len(), initial_len + prepended);
        assert_eq!(thread.transcript[prepended].id(), first_id_before);
        assert_eq!(thread.archived_history_page_count(), 1);

        // Stream deltas into a brand-new tail item, then append in place to the same item.
        let first_batch = StreamBatchFlush {
            thread_id: "thr-m0-layout".into(),
            item_id: "msg-stream-99".into(),
            delta: "流式段落第一段".into(),
            merged_chunks: 4,
        };
        let appended = store
            .apply_stream_batch(&first_batch)
            .expect("creates new assistant message");
        assert_eq!(
            appended,
            StreamApplyResult::AppendedNew {
                index: initial_len + prepended
            }
        );

        let second_batch = StreamBatchFlush {
            thread_id: "thr-m0-layout".into(),
            item_id: "msg-stream-99".into(),
            delta: "\n\n```rust\nlet x = 1;".into(),
            merged_chunks: 3,
        };
        let updated = store
            .apply_stream_batch(&second_batch)
            .expect("updates existing assistant message in place");
        assert_eq!(
            updated,
            StreamApplyResult::UpdatedExisting {
                index: initial_len + prepended
            }
        );

        let tail = store.active_thread().unwrap().transcript.last().unwrap();
        assert_eq!(
            tail.copyable_message_text(),
            Some("流式段落第一段\n\n```rust\nlet x = 1;")
        );
    }
}
