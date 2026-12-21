//! Unified `Ctrl+K` quick-search & application command palette overlay (`V4-07`).
//!
//! Strictly decoupled from the left sidebar search input (`WorkbenchStore::filter`),
//! supports real-time FTS5 thread title + body search in keyword mode, strictly intercepts
//! `>`-prefixed application commands without ever dispatching remote search, and preserves
//! Chinese IME composition (`is_composing()`).

use std::collections::BTreeMap;

use gpui::{
    Context, Entity, InteractiveElement, IntoElement, MouseButton, ParentElement, Pixels, Point,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, WeakFocusHandle, Window, div,
    prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::{Input, InputState};
use gpui_kit_assets::IconName;
use workbench_core::model::{
    SearchHighlightSpan, ThreadPromptAnchor, ThreadSearchPage, ThreadSearchResult, ThreadSummary,
    TranscriptItem, WorkbenchStore, WorkspaceProject, build_match_snippet, find_highlight_spans,
    split_search_terms,
};

use crate::theme::GpuiTheme;

use super::WorkbenchShell;

pub const PALETTE_SEARCH_PAGE_SIZE: usize = 20;

/// Built-in application commands surfaced in `Ctrl+K` when input starts with `>` (`V4-07` / `005` F2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteCommandKind {
    NewThreadDefault,
    NewThreadCodex,
    NewThreadPi,
    NewThreadAgy,
    FilterSidebar,
    FocusComposer,
    SelectModel,
    SelectThinking,
    SelectAgyMode,
    OpenPending,
    OpenChanges,
    OpenLibrary,
    OpenSessionPrompts,
    OpenSettings,
    OpenWorkspaces,
    OpenPeers,
    OpenMonitor,
    OpenLocalDir,
    ImportLocalSessions,
    ToggleTheme,
    ToggleReduceMotion,
    ToggleRightPanel,
    ToggleSessionNavMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaletteCommandSpec {
    pub kind: PaletteCommandKind,
    pub title: &'static str,
    pub description: &'static str,
    pub shortcut: Option<&'static str>,
    pub keywords: &'static str,
}

pub const PALETTE_COMMANDS: [PaletteCommandSpec; 23] = [
    PaletteCommandSpec {
        kind: PaletteCommandKind::NewThreadDefault,
        title: "按默认引擎新建会话",
        description: "按当前项目或全局解析出的默认引擎创建新会话",
        shortcut: Some("Ctrl+N"),
        keywords: "new thread default 新建 默认 会话",
    },
    PaletteCommandSpec {
        kind: PaletteCommandKind::NewThreadCodex,
        title: "新建 Codex 会话",
        description: "在当前工作区以 Codex 引擎创建新会话",
        shortcut: None,
        keywords: "new thread codex 新建 会话 引擎",
    },
    PaletteCommandSpec {
        kind: PaletteCommandKind::NewThreadPi,
        title: "新建 Pi 会话",
        description: "在当前工作区以 Pi 引擎创建新会话",
        shortcut: None,
        keywords: "new thread pi 新建 会话 引擎",
    },
    PaletteCommandSpec {
        kind: PaletteCommandKind::NewThreadAgy,
        title: "新建 agy 会话",
        description: "在当前工作区以 agy 引擎创建新会话",
        shortcut: None,
        keywords: "new thread agy antigravity 新建 会话 引擎",
    },
    PaletteCommandSpec {
        kind: PaletteCommandKind::FilterSidebar,
        title: "筛选侧栏会话",
        description: "展开并聚焦侧栏行内过滤输入框",
        shortcut: None,
        keywords: "filter sidebar tree 筛选 过滤 侧栏",
    },
    PaletteCommandSpec {
        kind: PaletteCommandKind::FocusComposer,
        title: "聚焦输入坞",
        description: "将键盘焦点直接移动到对话输入区",
        shortcut: None,
        keywords: "focus composer input 聚焦 输入 输入框",
    },
    PaletteCommandSpec {
        kind: PaletteCommandKind::SelectModel,
        title: "选择模型",
        description: "打开当前引擎的模型选择器",
        shortcut: Some("Ctrl+Shift+M"),
        keywords: "model picker 选择 模型 切换",
    },
    PaletteCommandSpec {
        kind: PaletteCommandKind::SelectThinking,
        title: "选择思考档位",
        description: "打开推理/思考深度档位选择器",
        shortcut: Some("Ctrl+Shift+T"),
        keywords: "thinking reasoning 思考 推理 档位",
    },
    PaletteCommandSpec {
        kind: PaletteCommandKind::SelectAgyMode,
        title: "切换 agy 执行模式",
        description: "在本地 agy 会话中打开权限/执行模式菜单",
        shortcut: Some("Ctrl+Shift+P"),
        keywords: "agy mode permission 模式 权限",
    },
    PaletteCommandSpec {
        kind: PaletteCommandKind::OpenPending,
        title: "查看待处理交互",
        description: "在右栏打开待审批与待回答列表",
        shortcut: None,
        keywords: "pending approval interaction 待处理 审批 交互",
    },
    PaletteCommandSpec {
        kind: PaletteCommandKind::OpenChanges,
        title: "查看会话改动 / Git",
        description: "在右栏打开已确认改动与工作区 Git 状态",
        shortcut: None,
        keywords: "changes diff git 改动 差异",
    },
    PaletteCommandSpec {
        kind: PaletteCommandKind::OpenLibrary,
        title: "打开文件库",
        description: "在右栏打开本会话资产与文件预览库",
        shortcut: None,
        keywords: "library files assets 文件库 资产 预览",
    },
    PaletteCommandSpec {
        kind: PaletteCommandKind::OpenSessionPrompts,
        title: "查看本会话提问",
        description: "在面板中浏览当前会话的全部历史提问并跳转",
        shortcut: None,
        keywords: "prompts rail jump 提问 历史 跳转",
    },
    PaletteCommandSpec {
        kind: PaletteCommandKind::OpenSettings,
        title: "打开设置",
        description: "打开独立设置窗口（外观与动效）",
        shortcut: Some("Ctrl+,"),
        keywords: "settings preferences appearance 设置 外观 偏好",
    },
    PaletteCommandSpec {
        kind: PaletteCommandKind::OpenWorkspaces,
        title: "打开工作区管理",
        description: "管理本地目录、默认引擎与 Worktree 策略",
        shortcut: None,
        keywords: "workspaces projects worktree 工作区 项目 管理",
    },
    PaletteCommandSpec {
        kind: PaletteCommandKind::OpenPeers,
        title: "打开多主机与中继",
        description: "管理远程配对主机、Tailscale 与云端 Relay",
        shortcut: None,
        keywords: "peers remote relay tailscale 多主机 配对 中继",
    },
    PaletteCommandSpec {
        kind: PaletteCommandKind::OpenMonitor,
        title: "打开运行监控",
        description: "查看进程树内存遥测与空闲回收门禁",
        shortcut: None,
        keywords: "monitor memory telemetry process 运行 监控 内存 进程",
    },
    PaletteCommandSpec {
        kind: PaletteCommandKind::OpenLocalDir,
        title: "打开本地目录",
        description: "选择本地项目文件夹并加入工作区树",
        shortcut: Some("Ctrl+O"),
        keywords: "open folder directory local workspace 打开 本地 目录 文件夹",
    },
    PaletteCommandSpec {
        kind: PaletteCommandKind::ImportLocalSessions,
        title: "扫描并导入本地会话",
        description: "只读扫描本机 Codex / agy / Pi 历史会话并批量导入",
        shortcut: None,
        keywords: "import scan local sessions codex agy pi 扫描 导入 本地 历史 会话",
    },
    PaletteCommandSpec {
        kind: PaletteCommandKind::ToggleTheme,
        title: "切换浅色/深色主题",
        description: "在 Zinc Dark 与 Zinc Light 之间即时切换",
        shortcut: None,
        keywords: "theme dark light mode 切换 浅色 深色 主题",
    },
    PaletteCommandSpec {
        kind: PaletteCommandKind::ToggleReduceMotion,
        title: "切换减弱动态",
        description: "切换减弱动态 / 完整动态并同步双窗",
        shortcut: None,
        keywords: "reduce motion animation accessibility 切换 减弱动态 动效",
    },
    PaletteCommandSpec {
        kind: PaletteCommandKind::ToggleRightPanel,
        title: "切换右栏检查器",
        description: "展开或收起右侧检查器面板",
        shortcut: None,
        keywords: "right panel inspector changes files session 切换 右栏 检查器",
    },
    PaletteCommandSpec {
        kind: PaletteCommandKind::ToggleSessionNavMode,
        title: "切换会话布局：侧栏 / 顶部标签",
        description: "在左侧栏列表模式与主区域顶部会话标签页模式间切换",
        shortcut: None,
        keywords: "tabs sidebar nav session layout 切换 会话 布局 侧栏 顶部 标签",
    },
];

impl PaletteCommandSpec {
    pub fn icon(self) -> IconName {
        match self.kind {
            PaletteCommandKind::NewThreadDefault
            | PaletteCommandKind::NewThreadCodex
            | PaletteCommandKind::NewThreadPi
            | PaletteCommandKind::NewThreadAgy => IconName::Plus,
            PaletteCommandKind::FilterSidebar => IconName::Search,
            PaletteCommandKind::FocusComposer => IconName::MessageSquare,
            PaletteCommandKind::SelectModel
            | PaletteCommandKind::SelectThinking
            | PaletteCommandKind::SelectAgyMode => IconName::SlidersHorizontal,
            PaletteCommandKind::OpenPending => IconName::ShieldCheck,
            PaletteCommandKind::OpenChanges => IconName::GitCompare,
            PaletteCommandKind::OpenLibrary => IconName::Folder,
            PaletteCommandKind::OpenSessionPrompts => IconName::List,
            PaletteCommandKind::OpenSettings => IconName::SlidersHorizontal,
            PaletteCommandKind::OpenWorkspaces => IconName::Folder,
            PaletteCommandKind::OpenPeers => IconName::Globe,
            PaletteCommandKind::OpenMonitor => IconName::Activity,
            PaletteCommandKind::OpenLocalDir => IconName::FolderPlus,
            PaletteCommandKind::ImportLocalSessions => IconName::Inbox,
            PaletteCommandKind::ToggleTheme => IconName::Sun,
            PaletteCommandKind::ToggleReduceMotion => IconName::Sparkles,
            PaletteCommandKind::ToggleRightPanel => IconName::PanelRightOpen,
            PaletteCommandKind::ToggleSessionNavMode => IconName::PanelTop,
        }
    }
}

/// Returns `true` iff `raw_query` activates `>`-prefixed application command mode.
pub fn is_palette_command_mode(raw_query: &str) -> bool {
    raw_query.trim_start().starts_with('>')
}

/// Filters built-in commands for a `>`-prefixed query (`>` shows all commands).
pub fn filter_palette_commands(raw_query: &str) -> Vec<PaletteCommandSpec> {
    let needle = raw_query
        .trim_start()
        .strip_prefix('>')
        .unwrap_or(raw_query)
        .trim();
    if needle.is_empty() {
        return PALETTE_COMMANDS.to_vec();
    }
    let terms = split_search_terms(needle);
    PALETTE_COMMANDS
        .iter()
        .copied()
        .filter(|spec| {
            let title_lower = spec.title.to_lowercase();
            let desc_lower = spec.description.to_lowercase();
            let kw_lower = spec.keywords.to_lowercase();
            terms.iter().all(|term| {
                let t = term.to_lowercase();
                title_lower.contains(&t) || desc_lower.contains(&t) || kw_lower.contains(&t)
            })
        })
        .collect()
}

/// Pure planning result for dispatching a `Ctrl+K` query change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteQueryDispatchPlan {
    /// `>` prefix entered: strictly intercepted in-memory, NEVER dispatches SQLite or remote search.
    CommandMode { commands: Vec<PaletteCommandKind> },
    /// Normal keyword search: searches local SQLite/FTS5 (NEVER remote hosts).
    LocalSearch { query: String },
}

pub fn plan_palette_query_change(raw_query: &str) -> PaletteQueryDispatchPlan {
    if is_palette_command_mode(raw_query) {
        let commands = filter_palette_commands(raw_query)
            .into_iter()
            .map(|c| c.kind)
            .collect();
        PaletteQueryDispatchPlan::CommandMode { commands }
    } else {
        PaletteQueryDispatchPlan::LocalSearch {
            query: raw_query.to_string(),
        }
    }
}

/// Pure in-memory fallback search over `WorkbenchStore::threads` when running without `CoreRuntime`.
pub fn search_store_threads_in_memory(
    store: &WorkbenchStore,
    raw_query: &str,
    limit: usize,
) -> (Vec<ThreadSummary>, BTreeMap<String, ThreadSearchResult>) {
    let trimmed = raw_query.trim();
    if trimmed.is_empty() {
        let threads: Vec<ThreadSummary> = store.threads.iter().take(limit).cloned().collect();
        return (threads, BTreeMap::new());
    }
    let terms = split_search_terms(trimmed);
    let mut matched_threads = Vec::new();
    let mut results = BTreeMap::new();

    for thread in &store.threads {
        let title_spans = find_highlight_spans(&thread.title, &terms);
        let title_matched = !title_spans.is_empty();

        let mut body_hit = None;
        let mut body_match_count = 0usize;
        for (idx, item) in thread.transcript.iter().enumerate() {
            let (role, content) = match item {
                TranscriptItem::UserMessage { content, .. } => (
                    workbench_core::model::SearchMatchRole::User,
                    content.as_str(),
                ),
                TranscriptItem::AssistantMessage {
                    content,
                    is_streaming: false,
                    ..
                } => (
                    workbench_core::model::SearchMatchRole::Assistant,
                    content.as_str(),
                ),
                _ => continue,
            };
            let spans = find_highlight_spans(content, &terms);
            if !spans.is_empty() {
                body_match_count += 1;
                if body_hit.is_none() {
                    let (snippet, snippet_highlights, _) = build_match_snippet(content, &terms, 72);
                    body_hit = Some(workbench_core::model::TranscriptSearchHit {
                        item_seq: (idx + 1) as i64,
                        item_id: item.id().to_string(),
                        role,
                        snippet,
                        snippet_highlights,
                        source_highlight: spans.into_iter().next(),
                    });
                }
            }
        }

        if title_matched || body_hit.is_some() {
            let tid = thread.id.clone();
            matched_threads.push(thread.clone());
            results.insert(
                tid.clone(),
                ThreadSearchResult {
                    thread_id: tid,
                    title_matched,
                    title_highlights: title_spans,
                    body_hit,
                    body_match_count,
                },
            );
            if matched_threads.len() >= limit {
                break;
            }
        }
    }

    (matched_threads, results)
}

/// Key action resolved for `Ctrl+K` palette (respecting IME composition).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteKeyAction {
    PassThrough,
    MovePrev,
    MoveNext,
    AcceptSelected,
    Dismiss,
}

pub fn decide_palette_key_action(
    open: bool,
    is_composing: bool,
    item_count: usize,
    key: &str,
    ctrl_or_alt: bool,
) -> PaletteKeyAction {
    if !open || is_composing || ctrl_or_alt {
        return PaletteKeyAction::PassThrough;
    }
    if key.eq_ignore_ascii_case("escape") {
        return PaletteKeyAction::Dismiss;
    }
    if item_count == 0 {
        return PaletteKeyAction::PassThrough;
    }
    if key.eq_ignore_ascii_case("up") || key.eq_ignore_ascii_case("arrowup") {
        PaletteKeyAction::MovePrev
    } else if key.eq_ignore_ascii_case("down") || key.eq_ignore_ascii_case("arrowdown") {
        PaletteKeyAction::MoveNext
    } else if key.eq_ignore_ascii_case("enter") || key.eq_ignore_ascii_case("return") {
        PaletteKeyAction::AcceptSelected
    } else {
        PaletteKeyAction::PassThrough
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Scope {
    #[default]
    All,
    Threads,
    Messages,
    Workspaces,
    Settings,
}

const SCOPES: [(Scope, &str); 5] = [
    (Scope::All, "全部"),
    (Scope::Threads, "会话"),
    (Scope::Messages, "消息"),
    (Scope::Workspaces, "工作区"),
    (Scope::Settings, "设置"),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Row {
    Thread(usize),
    Message(usize),
    Workspace(usize),
    Prompt(usize),
    File(usize),
    Command(PaletteCommandKind),
}

/// State owned by `WorkbenchShell` for the independent `Ctrl+K` overlay (`V4-07`).
pub struct CommandPaletteState {
    pub(super) scope: Scope,
    open_generation: u64,
    workspaces: Vec<WorkspaceProject>,
    source_key: Option<String>,
    prompts: Vec<ThreadPromptAnchor>,
    changes: Vec<(String, String)>,
    pub open: bool,
    pub query: String,
    pub awaiting_query: Option<String>,
    pub threads: Vec<ThreadSummary>,
    pub results_by_thread: BTreeMap<String, ThreadSearchResult>,
    pub selected_index: usize,
    pub scroll_handle: ScrollHandle,
    pub scroll_to_selected: bool,
    pub saved_sidebar_scroll: Option<Point<Pixels>>,
    pub saved_focus: Option<WeakFocusHandle>,
}

impl Default for CommandPaletteState {
    fn default() -> Self {
        Self {
            scope: Scope::All,
            open_generation: 0,
            workspaces: Vec::new(),
            source_key: None,
            prompts: Vec::new(),
            changes: Vec::new(),
            open: false,
            query: String::new(),
            awaiting_query: None,
            threads: Vec::new(),
            results_by_thread: BTreeMap::new(),
            selected_index: 0,
            scroll_handle: ScrollHandle::new(),
            scroll_to_selected: false,
            saved_sidebar_scroll: None,
            saved_focus: None,
        }
    }
}

impl CommandPaletteState {
    pub fn seed_from_store(&mut self, store: &WorkbenchStore) {
        self.workspaces.clone_from(&store.workspaces);
        self.source_key = store.active_composer_draft_key();
        self.prompts.clear();
        self.changes.clear();
        if let Some(thread) = store.active_display_thread() {
            self.prompts = store
                .prompt_anchors_for_thread(thread)
                .into_iter()
                .rev()
                .take(PALETTE_SEARCH_PAGE_SIZE)
                .collect();
            if store.active_remote_thread.is_none() {
                self.changes.extend(
                    thread
                        .turn_changes
                        .iter()
                        .filter(|file| file.confirmed)
                        .map(|file| {
                            (
                                file.path.clone(),
                                format!("本回合 · +{} −{}", file.additions, file.deletions),
                            )
                        }),
                );
            }
        }
        self.threads = store
            .threads
            .iter()
            .take(PALETTE_SEARCH_PAGE_SIZE)
            .cloned()
            .collect();
        self.results_by_thread.clear();
        self.selected_index = 0;
        self.scroll_to_selected = true;
    }

    pub fn apply_search_page(&mut self, page: &ThreadSearchPage) {
        // SearchResults shares the sidebar channel. Never accept an old query or a later page.
        if !self.open
            || page.inbox_only
            || page.page != 0
            || page.query != self.query
            || self.awaiting_query.as_deref() != Some(page.query.as_str())
            || is_palette_command_mode(&self.query)
        {
            return;
        }
        self.awaiting_query = None;
        self.threads = page.threads.clone();
        self.results_by_thread.clear();
        if !page.query.trim().is_empty() {
            for res in &page.results {
                self.results_by_thread
                    .insert(res.thread_id.clone(), res.clone());
            }
        }
        self.clamp_selection();
        self.scroll_to_selected = true;
    }

    // Render, keyboard navigation and mouse activation all use this exact ordering.
    fn rows(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        let commands_only = is_palette_command_mode(&self.query);
        if !commands_only {
            // During debounce Enter must not execute a command that temporarily
            // occupies the first row while a thread or message lookup is in flight.
            if self.awaiting_query.is_some()
                && matches!(self.scope, Scope::All | Scope::Threads | Scope::Messages)
            {
                return rows;
            }
            if matches!(self.scope, Scope::All | Scope::Threads | Scope::Messages) {
                for (index, thread) in self.threads.iter().enumerate() {
                    let result = self.results_by_thread.get(&thread.id);
                    if self.scope != Scope::Messages
                        && (self.query.trim().is_empty() || result.is_some_and(|r| r.title_matched))
                    {
                        rows.push(Row::Thread(index));
                    }
                    if self.scope != Scope::Threads && result.is_some_and(|r| r.body_hit.is_some())
                    {
                        rows.push(Row::Message(index));
                    }
                }
            }
            if self.query.trim().is_empty() && matches!(self.scope, Scope::All | Scope::Messages) {
                rows.extend((0..self.prompts.len()).map(Row::Prompt));
            }
            if matches!(self.scope, Scope::All | Scope::Workspaces) {
                let terms = split_search_terms(&self.query);
                for (i, (path, _)) in self.changes.iter().enumerate() {
                    if terms
                        .iter()
                        .all(|t| path.to_lowercase().contains(&t.to_lowercase()))
                    {
                        rows.push(Row::File(i));
                    }
                }
                for (i, ws) in self.workspaces.iter().enumerate() {
                    let label = format!("{} {}", ws.name, ws.path).to_lowercase();
                    if terms
                        .iter()
                        .all(|term| label.contains(&term.to_lowercase()))
                    {
                        rows.push(Row::Workspace(i));
                    }
                }
            }
        }
        if commands_only || matches!(self.scope, Scope::All | Scope::Settings) {
            for cmd in filter_palette_commands(&self.query) {
                if commands_only
                    || self.scope == Scope::All
                    || matches!(
                        cmd.kind,
                        PaletteCommandKind::OpenSettings
                            | PaletteCommandKind::OpenWorkspaces
                            | PaletteCommandKind::OpenPeers
                            | PaletteCommandKind::OpenMonitor
                            | PaletteCommandKind::ToggleTheme
                            | PaletteCommandKind::ToggleReduceMotion
                    )
                {
                    rows.push(Row::Command(cmd.kind));
                }
            }
        }
        rows
    }

    pub fn active_item_count(&self) -> usize {
        self.rows().len()
    }

    pub fn clamp_selection(&mut self) {
        let len = self.active_item_count();
        if len == 0 {
            self.selected_index = 0;
        } else if self.selected_index >= len {
            self.selected_index = len - 1;
        }
    }

    pub fn step_selection(&mut self, delta: isize) {
        let len = self.active_item_count();
        if len == 0 {
            self.selected_index = 0;
            return;
        }
        self.selected_index = super::compose::step_wrapped_index(self.selected_index, len, delta);
        self.scroll_to_selected = true;
    }
}

impl WorkbenchShell {
    fn set_palette_scope(&mut self, scope: Scope, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_any_input_composing(cx) {
            return;
        }
        self.palette.scope = scope;
        self.palette.selected_index = 0;
        self.palette.scroll_to_selected = true;
        self.palette_input.update(cx, |input, cx| {
            if is_palette_command_mode(&self.palette.query) {
                input.set_value("", window, cx);
            }
            input.focus(window, cx);
        });
        if is_palette_command_mode(&self.palette.query) {
            self.on_palette_query_changed(String::new(), cx);
        }
        cx.notify();
    }

    pub(super) fn cycle_palette_scope(
        &mut self,
        reverse: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current_scope = if is_palette_command_mode(&self.palette.query) {
            Scope::All
        } else {
            self.palette.scope
        };
        let current = SCOPES
            .iter()
            .position(|(s, _)| *s == current_scope)
            .unwrap_or(0);
        let next =
            super::compose::step_wrapped_index(current, SCOPES.len(), if reverse { -1 } else { 1 });
        self.set_palette_scope(SCOPES[next].0, window, cx);
    }

    pub(super) fn accept_palette_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.palette.open || self.is_any_input_composing(cx) {
            return;
        }
        if is_palette_command_mode(&self.palette.query) {
            self.activate_palette_selected(window, cx);
            return;
        }
        let Some(row) = self
            .palette
            .rows()
            .get(self.palette.selected_index)
            .copied()
        else {
            return;
        };
        match row {
            Row::Command(kind) => self.execute_palette_command(kind, window, cx),
            Row::Workspace(i) => {
                let id = self.palette.workspaces[i].id.clone();
                self.close_command_palette(false, window, cx);
                self.start_new_thread(Some(id), window, cx);
            }
            Row::Prompt(i) => {
                let anchor = self.palette.prompts[i].clone();
                self.close_command_palette(true, window, cx);
                if self.palette.source_key == self.store.active_composer_draft_key() {
                    self.jump_to_prompt_anchor(anchor, cx);
                }
            }
            Row::File(i) => {
                let path = self.palette.changes[i].0.clone();
                self.close_command_palette(true, window, cx);
                if self.palette.source_key == self.store.active_composer_draft_key() {
                    self.layout
                        .ensure_right_panel_visible(f32::from(window.viewport_size().width));
                    self.select_right_tab(crate::right_panel::RightPanelViewTab::Files, window, cx);
                    self.open_workspace_file_preview(path, cx);
                }
            }
            Row::Thread(i) | Row::Message(i) => {
                let thread = &self.palette.threads[i];
                let id = thread.id.clone();
                let hit = if matches!(row, Row::Message(_)) {
                    self.palette
                        .results_by_thread
                        .get(&id)
                        .and_then(|r| r.body_hit.clone())
                } else {
                    None
                };
                // Search can return a thread outside the filtered sidebar page. The navigation
                // API resolves by ID in the store before it requests the actual transcript.
                if !self.store.threads.iter().any(|existing| existing.id == id) {
                    self.store.threads.push(thread.clone());
                }
                self.activate_palette_thread_result(id, hit, window, cx);
            }
        }
    }
}

pub fn render_command_palette_modal(
    theme: &GpuiTheme,
    palette: &mut CommandPaletteState,
    palette_input: &Entity<InputState>,
    store: &WorkbenchStore,
    window: &mut Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement + use<> {
    let pulse_gen = cx
        .try_global::<crate::theme::motion::ShellMotionSnapshot>()
        .map_or(0, |s| s.palette_open_gen);
    let pulse =
        crate::theme::motion::sample_popover_pulse("popover-pulse-palette", pulse_gen, window, cx);
    let command_mode = is_palette_command_mode(&palette.query);
    if palette.open_generation != pulse_gen {
        palette.open_generation = pulse_gen;
        palette.scope = Scope::All;
    }
    palette.clamp_selection();
    let selected_index = palette.selected_index;
    if palette.scroll_to_selected {
        palette.scroll_to_selected = false;
        palette.scroll_handle.scroll_to_item(selected_index);
    }

    let is_composing = palette_input.read(cx).is_composing();
    let press_bg = theme.press_bg();
    let scroll_handle = palette.scroll_handle.clone();
    let rows = palette.rows();
    let height = f32::from(window.viewport_size().height);
    let max_height = (height * 0.88 - 16.).clamp(120., 520.);
    let list_height = (rows.len() as f32 * 38. + 12.)
        .max(64.)
        .min(max_height - 120.);
    let scope = palette.scope;
    let searching = palette.awaiting_query.is_some()
        && matches!(scope, Scope::All | Scope::Threads | Scope::Messages);
    let tabs = SCOPES
        .into_iter()
        .map(|(tab, label)| {
            let active = if command_mode {
                tab == Scope::All
            } else {
                scope == tab
            };
            div()
                .id(SharedString::from(format!("palette-tab-{label}")))
                .relative()
                .h_full()
                .px(px(9.))
                .flex()
                .items_center()
                .cursor_pointer()
                .text_size(px(theme.typo.caption_size))
                .font_weight(if active {
                    gpui::FontWeight::SEMIBOLD
                } else {
                    gpui::FontWeight::NORMAL
                })
                .text_color(if active { theme.text } else { theme.text_muted })
                .hover(|s| s.bg(theme.hover))
                .on_click(
                    cx.listener(move |this, _, window, cx| this.set_palette_scope(tab, window, cx)),
                )
                .child(label)
                .when(active, |tab| {
                    tab.child(
                        div()
                            .absolute()
                            .bottom_0()
                            .left(px(10.))
                            .right(px(10.))
                            .h(px(2.))
                            .bg(theme.brand),
                    )
                })
        })
        .collect::<Vec<_>>();
    let results = rows
        .iter()
        .enumerate()
        .map(|(idx, &row)| {
            let (icon, title, spans, detail): (_, &str, &[SearchHighlightSpan], String) = match row
            {
                Row::Command(kind) => {
                    let spec = PALETTE_COMMANDS.iter().find(|c| c.kind == kind).unwrap();
                    (
                        spec.icon(),
                        spec.title,
                        &[],
                        spec.shortcut
                            .map(crate::shortcut_label)
                            .unwrap_or_else(|| spec.description.to_owned()),
                    )
                }
                Row::Workspace(i) => {
                    let ws = &palette.workspaces[i];
                    (
                        IconName::Folder,
                        &ws.name,
                        &[],
                        format!("新建草稿 · {}", ws.path),
                    )
                }
                Row::Prompt(i) => {
                    let prompt = &palette.prompts[i];
                    (
                        IconName::Search,
                        &prompt.prompt_preview,
                        &[],
                        format!("第 {} 问 · {}", prompt.turn_index, prompt.timestamp),
                    )
                }
                Row::File(i) => {
                    let (path, summary) = &palette.changes[i];
                    (IconName::Folder, path, &[], summary.clone())
                }
                Row::Thread(i) => {
                    let thread = &palette.threads[i];
                    let ws = store
                        .workspace_by_id(&thread.workspace_id)
                        .map_or("本地项目", |ws| ws.name.as_str());
                    let spans = palette
                        .results_by_thread
                        .get(&thread.id)
                        .map_or(&[][..], |r| r.title_highlights.as_slice());
                    (
                        IconName::Bot,
                        &thread.title,
                        spans,
                        format!("{} · {}", ws, thread.harness.label()),
                    )
                }
                Row::Message(i) => {
                    let thread = &palette.threads[i];
                    let hit = palette.results_by_thread[&thread.id]
                        .body_hit
                        .as_ref()
                        .unwrap();
                    (
                        IconName::Search,
                        &hit.snippet,
                        &hit.snippet_highlights,
                        thread.title.clone(),
                    )
                }
            };
            let selected = idx == selected_index;
            let query = palette.query.clone();
            div()
                .id(SharedString::from(format!("palette-result-{idx}")))
                .relative()
                .flex()
                .items_center()
                .gap(px(9.))
                .flex_shrink_0()
                .h(px(38.))
                .px(px(10.))
                .rounded(theme.r_control)
                .cursor_pointer()
                .when(selected, |el| {
                    el.bg(theme.active).child(
                        div()
                            .absolute()
                            .left_0()
                            .top(px(10.))
                            .w(px(2.))
                            .h(px(18.))
                            .bg(theme.brand),
                    )
                })
                .when(!selected, |el| el.hover(|s| s.bg(theme.hover)))
                .active(move |s| s.bg(press_bg))
                .on_click(cx.listener(move |this, _, window, cx| {
                    if this.palette.query == query
                        && this.palette.scope == scope
                        && this.palette.open_generation == pulse_gen
                        && this.palette.rows().get(idx) == Some(&row)
                    {
                        this.palette.selected_index = idx;
                        this.accept_palette_row(window, cx);
                    }
                }))
                .child(
                    svg()
                        .path(icon.path())
                        .size(px(16.))
                        .flex_shrink_0()
                        .text_color(theme.text_muted),
                )
                .child(render_highlighted_line(
                    theme,
                    title,
                    spans,
                    theme.text,
                    theme.typo.ui_sm_size,
                    gpui::FontWeight::MEDIUM,
                ))
                .child(
                    div()
                        .max_w(px(188.))
                        .truncate()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .child(detail),
                )
        })
        .collect::<Vec<_>>();

    div()
        .id("command-palette-backdrop")
        .absolute()
        .inset_0()
        .occlude()
        .bg(theme.scrim)
        .flex()
        .items_start()
        .justify_center()
        .pt(px(height * 0.12))
        .px(px(16.))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, window, cx| {
                if !this.is_any_input_composing(cx) {
                    this.close_command_palette(true, window, cx);
                }
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(|this, _, window, cx| {
                if !this.is_any_input_composing(cx) {
                    this.close_command_palette(true, window, cx);
                }
            }),
        )
        .child(
            div()
                .id("command-palette-card")
                .mt(px(4.0 * (1.0 - pulse)))
                .opacity(0.88 + 0.12 * pulse)
                .w(px(600.))
                .max_w_full()
                .max_h(px(max_height))
                .rounded(px(14.))
                .backdrop_blur(px(22.))
                .bg(match theme.mode {
                    workbench_core::theme::ThemeMode::Dark => {
                        gpui::Hsla::from(gpui::rgb(0x1c1d23)).opacity(0.82)
                    }
                    workbench_core::theme::ThemeMode::Light => {
                        gpui::Hsla::from(gpui::rgb(0xffffff)).opacity(0.86)
                    }
                })
                .border_1()
                .border_color(theme.line_strong)
                .shadow(theme.sh_overlay.clone())
                .overflow_hidden()
                .flex()
                .flex_col()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_mouse_down(MouseButton::Right, |_, _, cx| {
                    cx.stop_propagation();
                })
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .left(px(12.))
                        .right(px(12.))
                        .h(px(1.))
                        .bg(theme.glass_edge),
                )
                // Top search / command input bar
                .child(
                    div()
                        .px(px(12.))
                        .h(px(50.))
                        .flex_shrink_0()
                        .border_b_1()
                        .border_color(theme.line)
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            svg()
                                .path(if command_mode {
                                    IconName::Terminal.path()
                                } else {
                                    IconName::Search.path()
                                })
                                .size(px(15.))
                                .flex_shrink_0()
                                .text_color(if command_mode {
                                    theme.brand
                                } else {
                                    theme.text_muted
                                }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(px(theme.typo.ui_size))
                                .child(
                                    Input::new(palette_input)
                                        .text_color(theme.text)
                                        .bg(gpui::transparent_black())
                                        .appearance(false)
                                        .bordered(false)
                                        .text_size(px(theme.typo.ui_size)),
                                ),
                        )
                        .child(
                            div()
                                .px(px(6.))
                                .h(px(26.))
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
                                        .text_color(theme.text_faint)
                                        .child(if is_composing {
                                            "组词中"
                                        } else if searching {
                                            "搜索中…"
                                        } else if command_mode {
                                            "应用命令"
                                        } else {
                                            "输入 > 切命令"
                                        }),
                                ),
                        ),
                )
                .child(
                    div()
                        .h(px(34.))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .px(px(6.))
                        .border_b_1()
                        .border_color(theme.line)
                        .children(tabs),
                )
                .child(
                    div()
                        .id("command-palette-list")
                        .track_scroll(&scroll_handle)
                        .h(px(list_height))
                        .min_h(px(0.))
                        .p(px(6.))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .when(results.is_empty(), |list| {
                            list.child(render_empty_palette_notice(
                                theme,
                                if searching {
                                    "正在搜索…"
                                } else if scope == Scope::Messages && palette.query.is_empty() {
                                    "输入关键词搜索消息正文"
                                } else {
                                    "没有匹配的结果"
                                },
                            ))
                        })
                        .children(results),
                )
                // Bottom keyboard hint bar
                .child(
                    div()
                        .px(px(12.))
                        .h(px(34.))
                        .border_t_1()
                        .border_color(theme.line)
                        .bg(theme.inset)
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .flex_shrink_0()
                        .child("Tab 切换范围")
                        .child("↑↓ 选择 · Enter 确认 · Esc 返回"),
                ),
        )
}

fn render_empty_palette_notice(theme: &GpuiTheme, text: &'static str) -> impl IntoElement {
    div()
        .px(px(12.))
        .py(px(24.))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(theme.typo.ui_sm_size))
        .text_color(theme.text_faint)
        .child(text)
}

fn render_highlighted_line(
    theme: &GpuiTheme,
    text: &str,
    spans: &[SearchHighlightSpan],
    base_color: gpui::Hsla,
    font_size: f32,
    weight: gpui::FontWeight,
) -> impl IntoElement + use<> {
    let font_size = font_size.max(workbench_core::theme::MIN_FONT_SIZE_DIP);
    if spans.is_empty() {
        return div()
            .flex_1()
            .min_w(px(0.))
            .text_size(px(font_size))
            .font_weight(weight)
            .text_color(base_color)
            .truncate()
            .child(text.to_string())
            .into_any_element();
    }
    let runs: Vec<(std::ops::Range<usize>, gpui::HighlightStyle)> = spans
        .iter()
        .filter(|s| {
            s.start < s.end
                && s.end <= text.len()
                && text.is_char_boundary(s.start)
                && text.is_char_boundary(s.end)
        })
        .map(|s| {
            (
                s.as_range(),
                gpui::HighlightStyle {
                    background_color: Some(theme.search_match_highlight()),
                    color: Some(theme.text),
                    font_weight: Some(gpui::FontWeight::SEMIBOLD),
                    ..Default::default()
                },
            )
        })
        .collect();
    div()
        .flex_1()
        .min_w(px(0.))
        .text_size(px(font_size))
        .font_weight(weight)
        .text_color(base_color)
        .truncate()
        .child(gpui::StyledText::new(text.to_string()).with_highlights(runs))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_or_unrequested_page_cannot_replace_a_new_query() {
        let mut state = CommandPaletteState {
            open: true,
            query: "新".into(),
            awaiting_query: Some("新".into()),
            ..Default::default()
        };
        let mut page = ThreadSearchPage {
            query: "旧".into(),
            inbox_only: false,
            page: 0,
            page_size: 20,
            total_matches: 0,
            has_more: false,
            threads: Vec::new(),
            results: Vec::new(),
        };
        state.apply_search_page(&page);
        assert_eq!(state.awaiting_query.as_deref(), Some("新"));
        page.query = "新".into();
        state.apply_search_page(&page);
        assert!(state.awaiting_query.is_none());
        page.threads = WorkbenchStore::with_demo_data().threads;
        state.apply_search_page(&page);
        assert!(state.threads.is_empty());
    }

    #[test]
    fn scopes_keep_keyboard_rows_in_sync_and_hide_pending_hits() {
        let store = WorkbenchStore::with_demo_data();
        let mut state = CommandPaletteState::default();
        state.seed_from_store(&store);
        state.scope = Scope::Threads;
        assert!(state.active_item_count() > 0);
        state.awaiting_query = Some("new".into());
        assert_eq!(state.active_item_count(), 0);
        state.scope = Scope::Settings;
        assert!(
            state
                .rows()
                .iter()
                .any(|row| matches!(row, Row::Command(PaletteCommandKind::OpenSettings)))
        );
        state.step_selection(-1);
        assert_eq!(state.selected_index + 1, state.active_item_count());
        state.scope = Scope::Messages;
        assert!(state.rows().is_empty());
        state.query = ">".into();
        assert_eq!(state.active_item_count(), PALETTE_COMMANDS.len());
    }
}
