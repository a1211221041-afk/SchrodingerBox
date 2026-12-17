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
    HarnessKind, SearchHighlightSpan, ThreadSearchPage, ThreadSearchResult, ThreadSummary,
    TranscriptItem, WorkbenchStore, build_match_snippet, find_highlight_spans, split_search_terms,
};

use crate::theme::GpuiTheme;

use super::WorkbenchShell;

pub const PALETTE_SEARCH_PAGE_SIZE: usize = 20;

/// Built-in application commands surfaced in `Ctrl+K` when input starts with `>` (`V4-07`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteCommandKind {
    NewThreadCodex,
    NewThreadPi,
    NewThreadAgy,
    OpenSettings,
    OpenWorkspaces,
    OpenPeers,
    OpenMonitor,
    OpenLocalDir,
    ToggleTheme,
    ToggleReduceMotion,
    ToggleRightPanel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaletteCommandSpec {
    pub kind: PaletteCommandKind,
    pub title: &'static str,
    pub description: &'static str,
    pub shortcut: Option<&'static str>,
    pub keywords: &'static str,
}

pub const PALETTE_COMMANDS: [PaletteCommandSpec; 11] = [
    PaletteCommandSpec {
        kind: PaletteCommandKind::NewThreadCodex,
        title: "新建 Codex 会话",
        description: "在当前工作区以 Codex 引擎创建新会话",
        shortcut: Some("Ctrl+N"),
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
        description: "展开或收起右侧改动 / 文件 / 会话检查器",
        shortcut: None,
        keywords: "right panel inspector changes files session 切换 右栏 检查器",
    },
];

impl PaletteCommandSpec {
    pub fn icon(self) -> IconName {
        match self.kind {
            PaletteCommandKind::NewThreadCodex
            | PaletteCommandKind::NewThreadPi
            | PaletteCommandKind::NewThreadAgy => IconName::Plus,
            PaletteCommandKind::OpenSettings => IconName::SlidersHorizontal,
            PaletteCommandKind::OpenWorkspaces => IconName::Folder,
            PaletteCommandKind::OpenPeers => IconName::Globe,
            PaletteCommandKind::OpenMonitor => IconName::Activity,
            PaletteCommandKind::OpenLocalDir => IconName::FolderPlus,
            PaletteCommandKind::ToggleTheme => IconName::Sun,
            PaletteCommandKind::ToggleReduceMotion => IconName::Sparkles,
            PaletteCommandKind::ToggleRightPanel => IconName::PanelRightOpen,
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
                TranscriptItem::UserMessage { content, .. } => {
                    (workbench_core::model::SearchMatchRole::User, content.as_str())
                }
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

/// State owned by `WorkbenchShell` for the independent `Ctrl+K` overlay (`V4-07`).
pub struct CommandPaletteState {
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
        self.awaiting_query = None;
        self.threads = page.threads.clone();
        self.results_by_thread.clear();
        if !page.query.trim().is_empty() {
            for res in &page.results {
                self.results_by_thread
                    .insert(res.thread_id.clone(), res.clone());
            }
        }
        let max_ix = self.threads.len().saturating_sub(1);
        self.selected_index = self.selected_index.min(max_ix);
        self.scroll_to_selected = true;
    }

    pub fn active_item_count(&self) -> usize {
        if is_palette_command_mode(&self.query) {
            filter_palette_commands(&self.query).len()
        } else {
            self.threads.len()
        }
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
        let next = if delta < 0 {
            if self.selected_index == 0 {
                len - 1
            } else {
                self.selected_index - 1
            }
        } else {
            (self.selected_index + 1) % len
        };
        self.selected_index = next;
        self.scroll_to_selected = true;
    }
}

/// Renders the centered `Ctrl+K` quick-search & command palette overlay (`V4-07`).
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
    let pulse = crate::theme::motion::sample_popover_pulse(
        "popover-pulse-palette",
        pulse_gen,
        window,
        cx,
    );
    let command_mode = is_palette_command_mode(&palette.query);
    let commands = if command_mode {
        filter_palette_commands(&palette.query)
    } else {
        Vec::new()
    };
    palette.clamp_selection();
    let selected_index = palette.selected_index;
    if palette.scroll_to_selected {
        palette.scroll_to_selected = false;
        palette.scroll_handle.scroll_to_item(selected_index);
    }

    let is_composing = palette_input.read(cx).is_composing();
    let press_bg = theme.press_bg();
    let scroll_handle = palette.scroll_handle.clone();
    let palette_query_empty = palette.query.trim().is_empty();
    let palette_input_clone = palette_input.clone();

    let command_rows: Vec<_> = if command_mode {
        commands
            .into_iter()
            .enumerate()
            .map(|(idx, spec)| {
                let is_selected = idx == selected_index;
                render_palette_command_row(theme, idx, spec, is_selected, press_bg, cx)
            })
            .collect()
    } else {
        Vec::new()
    };

    let thread_rows: Vec<_> = if !command_mode {
        palette
            .threads
            .iter()
            .enumerate()
            .map(|(idx, thread)| {
                let is_selected = idx == selected_index;
                let ws_name = store
                    .workspace_by_id(&thread.workspace_id)
                    .map(|w| w.name.as_str())
                    .unwrap_or("本地项目");
                let res = palette.results_by_thread.get(&thread.id);
                render_palette_thread_row(
                    theme,
                    idx,
                    thread,
                    ws_name,
                    res,
                    is_selected,
                    press_bg,
                    cx,
                )
            })
            .collect()
    } else {
        Vec::new()
    };

    div()
        .id("command-palette-backdrop")
        .absolute()
        .inset_0()
        .bg(theme.bg.opacity(0.62))
        .flex()
        .items_start()
        .justify_center()
        .pt(px(76.))
        .px(px(20.))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, window, cx| {
                this.close_command_palette(true, window, cx);
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(|this, _, window, cx| {
                this.close_command_palette(true, window, cx);
            }),
        )
        .child(
            div()
                .id("command-palette-card")
                .mt(px(4.0 * (1.0 - pulse)))
                .opacity(0.88 + 0.12 * pulse)
                .w(px(580.))
                .max_w_full()
                .max_h(px(460.))
                .rounded(theme.r_dock)
                .bg(theme.floating)
                .border_1()
                .border_color(theme.line_strong)
                .shadow(theme.sh_dock.clone())
                .overflow_hidden()
                .flex()
                .flex_col()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_mouse_down(MouseButton::Right, |_, _, cx| {
                    cx.stop_propagation();
                })
                // Top search / command input bar
                .child(
                    div()
                        .px(px(12.))
                        .py(px(10.))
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
                                    Input::new(&palette_input_clone)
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
                                        } else if command_mode {
                                            "应用命令"
                                        } else {
                                            "输入 > 切命令"
                                        }),
                                ),
                        ),
                )
                // Scrollable results body
                .child(
                    div()
                        .id("command-palette-list")
                        .track_scroll(&scroll_handle)
                        .flex_1()
                        .min_h(px(0.))
                        .max_h(px(360.))
                        .p(px(6.))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .when(command_mode, |list| {
                            if command_rows.is_empty() {
                                list.child(render_empty_palette_notice(
                                    theme,
                                    "没有匹配的内置应用命令（仅本地执行，绝不发往远端）",
                                ))
                            } else {
                                list.children(command_rows)
                            }
                        })
                        .when(!command_mode, |list| {
                            if thread_rows.is_empty() {
                                list.child(render_empty_palette_notice(
                                    theme,
                                    if palette_query_empty {
                                        "暂无本地会话，输入 > 可查看应用命令"
                                    } else {
                                        "未找到匹配的会话标题或本地聊天正文"
                                    },
                                ))
                            } else {
                                list.children(thread_rows)
                            }
                        }),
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
                        .child(if command_mode {
                            "命令模式 · 严格本地执行（不触达远端）"
                        } else {
                            "本地 FTS5 标题 + 正文搜索 · 独立于左侧栏筛选"
                        })
                        .child("↑↓ 选择 · Enter 确认 · Esc 关闭"),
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

fn render_palette_command_row(
    theme: &GpuiTheme,
    idx: usize,
    spec: PaletteCommandSpec,
    is_selected: bool,
    press_bg: gpui::Hsla,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement + use<> {
    let kind = spec.kind;
    div()
        .id(SharedString::from(format!("palette-cmd-{idx}")))
        .px(px(10.))
        .py(px(7.))
        .rounded(theme.r_control)
        .cursor_pointer()
        .bg(if is_selected {
            theme.active
        } else {
            gpui::Hsla::transparent_black()
        })
        .border_1()
        .border_color(if is_selected {
            theme.line_strong
        } else {
            gpui::Hsla::transparent_black()
        })
        .hover(|s| s.bg(theme.hover))
        .active(move |s| s.bg(press_bg))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.execute_palette_command(kind, window, cx);
        }))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .w(px(24.))
                        .h(px(24.))
                        .rounded(theme.r_chip)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .child(
                            svg()
                                .path(spec.icon().path())
                                .size(px(12.5))
                                .text_color(if is_selected {
                                    theme.text
                                } else {
                                    theme.text_muted
                                }),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .child(
                            div()
                                .text_size(px(theme.typo.ui_sm_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .truncate()
                                .child(spec.title),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .truncate()
                                .child(spec.description),
                        ),
                ),
        )
        .when_some(spec.shortcut, |row, sc| {
            row.child(
                div()
                    .px(px(6.))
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
                            .font(theme.fonts.mono_font.clone())
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text_muted)
                            .child(sc),
                    ),
            )
        })
}

#[allow(clippy::too_many_arguments)]
fn render_palette_thread_row(
    theme: &GpuiTheme,
    idx: usize,
    thread: &ThreadSummary,
    ws_name: &str,
    search_result: Option<&ThreadSearchResult>,
    is_selected: bool,
    press_bg: gpui::Hsla,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement + use<> {
    let tid = thread.id.clone();
    let body_hit = search_result.and_then(|r| r.body_hit.clone());
    let title_spans = search_result
        .map(|r| r.title_highlights.as_slice())
        .unwrap_or(&[]);

    div()
        .id(SharedString::from(format!("palette-thread-{idx}")))
        .px(px(10.))
        .py(px(7.))
        .rounded(theme.r_control)
        .cursor_pointer()
        .bg(if is_selected {
            theme.active
        } else {
            gpui::Hsla::transparent_black()
        })
        .border_1()
        .border_color(if is_selected {
            theme.line_strong
        } else {
            gpui::Hsla::transparent_black()
        })
        .hover(|s| s.bg(theme.hover))
        .active(move |s| s.bg(press_bg))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.activate_palette_thread_result(tid.clone(), body_hit.clone(), window, cx);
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
                                .px(px(6.))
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
                                        .child(ws_name.to_string()),
                                ),
                        )
                        .child(
                            div()
                                .px(px(6.))
                                .h(px(24.))
                                .rounded(theme.r_chip)
                                .bg(theme.inset)
                                .flex()
                                .items_center()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text_faint)
                                        .child(harness_badge_label(thread.harness)),
                                ),
                        )
                        .child(render_highlighted_line(
                            theme,
                            &thread.title,
                            title_spans,
                            theme.text,
                            theme.typo.ui_sm_size,
                            gpui::FontWeight::SEMIBOLD,
                        )),
                )
                .child(
                    div()
                        .font_features(theme.tabular_nums())
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_faint)
                        .flex_shrink_0()
                        .child(thread.updated_label.clone()),
                ),
        )
        .when_some(search_result.and_then(|r| r.body_hit.as_ref()), |col, hit| {
            col.child(
                div()
                    .pl(px(4.))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.))
                    .child(
                        div()
                            .px(px(5.))
                            .h(px(24.))
                            .rounded(theme.r_chip)
                            .bg(theme.inset)
                            .flex()
                            .items_center()
                            .flex_shrink_0()
                            .child(
                                div()
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_faint)
                                    .child(hit.role.label()),
                            ),
                    )
                    .child(render_highlighted_line(
                        theme,
                        &hit.snippet,
                        &hit.snippet_highlights,
                        theme.text_muted,
                        theme.typo.caption_size,
                        gpui::FontWeight::NORMAL,
                    )),
            )
        })
}

fn harness_badge_label(harness: HarnessKind) -> &'static str {
    match harness {
        HarnessKind::Codex => "Codex",
        HarnessKind::Pi => "Pi",
        HarnessKind::Agy => "agy",
    }
}

fn render_highlighted_line(
    theme: &GpuiTheme,
    text: &str,
    spans: &[SearchHighlightSpan],
    base_color: gpui::Hsla,
    font_size: f32,
    weight: gpui::FontWeight,
) -> impl IntoElement {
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
