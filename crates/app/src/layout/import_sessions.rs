//! Centered modal overlay for read-only discovery and batch idempotent import of local
//! external Harness sessions (Codex, Antigravity `agy`, and Pi).

use std::collections::BTreeSet;

use gpui::{
    AnyElement, Context, Entity, InteractiveElement, IntoElement, MouseButton, ParentElement,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window, div,
    prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::{Input, InputState};
use gpui_component::tooltip::Tooltip;
use gpui_kit_assets::IconName;
use workbench_core::command::UiCommand;
use workbench_core::model::{
    DEFAULT_TRANSCRIPT_PAGE_SIZE, DiscoveredLocalSession, HarnessKind, LocalSessionImportItem,
    LocalSessionImportOutcome, LocalSessionScanSummary, normalize_local_workspace_path,
    split_search_terms,
};

use crate::sidebar::render_engine_badge;
use crate::theme::{GpuiTheme, ToastTone};

use super::WorkbenchShell;

/// View-model state for the "扫描并导入本地会话" modal.
#[derive(Debug, Clone)]
pub struct ImportSessionsModalState {
    pub open: bool,
    pub scanning: bool,
    pub importing: bool,
    pub sessions: Vec<DiscoveredLocalSession>,
    pub skipped_count: usize,
    pub skipped_samples: Vec<String>,
    pub selected_keys: BTreeSet<(HarnessKind, String)>,
    pub engine_filter: Option<HarnessKind>,
    pub query: String,
    pub only_current_workspace: bool,
    pub current_workspace_path: Option<String>,
    pub error_message: Option<String>,
    /// Active thread ID snapshot captured when submitting an import batch so late responses
    /// never hijack a thread the user manually switched to in the meantime.
    pub import_origin_thread_id: Option<String>,
    pub scroll_handle: ScrollHandle,
}

impl Default for ImportSessionsModalState {
    fn default() -> Self {
        Self {
            open: false,
            scanning: false,
            importing: false,
            sessions: Vec::new(),
            skipped_count: 0,
            skipped_samples: Vec::new(),
            selected_keys: BTreeSet::new(),
            engine_filter: None,
            query: String::new(),
            only_current_workspace: false,
            current_workspace_path: None,
            error_message: None,
            import_origin_thread_id: None,
            scroll_handle: ScrollHandle::new(),
        }
    }
}

fn normalize_workspace_path_for_match(raw: &str, windows_semantics: bool) -> String {
    let normalized = normalize_local_workspace_path(raw);
    if !windows_semantics || normalized.is_empty() {
        return normalized;
    }
    let unified = normalized.replace('/', "\\");
    let trimmed = unified.trim_end_matches('\\');
    if trimmed.is_empty() {
        return "\\".to_string();
    }
    if trimmed.len() == 2 && trimmed.ends_with(':') {
        format!("{trimmed}\\")
    } else {
        trimmed.to_string()
    }
}

fn workspace_paths_match_with_platform(
    session_path: &str,
    target_workspace: &str,
    windows_semantics: bool,
) -> bool {
    let a = normalize_workspace_path_for_match(session_path, windows_semantics);
    let b = normalize_workspace_path_for_match(target_workspace, windows_semantics);
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if windows_semantics {
        a.eq_ignore_ascii_case(&b)
    } else {
        a == b
    }
}

fn workspace_paths_match(session_path: &str, target_workspace: &str) -> bool {
    workspace_paths_match_with_platform(session_path, target_workspace, cfg!(windows))
}

impl ImportSessionsModalState {
    pub fn apply_scan_summary(&mut self, summary: LocalSessionScanSummary) {
        self.scanning = false;
        self.error_message = None;
        self.sessions = summary.sessions;
        self.skipped_count = summary.skipped_count;
        self.skipped_samples = summary.skipped_samples;
        // Retain selections only for sessions still present and importable.
        let valid_importable: BTreeSet<(HarnessKind, String)> = self
            .sessions
            .iter()
            .filter(|s| s.is_importable())
            .map(DiscoveredLocalSession::dedupe_key)
            .collect();
        self.selected_keys.retain(|k| valid_importable.contains(k));
    }

    pub fn apply_import_outcome(&mut self, outcome: &LocalSessionImportOutcome) {
        self.importing = false;
        for thread in &outcome.imported_threads {
            let Some(native_sid) = thread.native_session_id.as_deref() else {
                continue;
            };
            for session in &mut self.sessions {
                if session.harness == thread.harness && session.external_session_id == native_sid {
                    session.already_imported = true;
                    session.existing_thread_id = Some(thread.id.clone());
                    session.existing_thread_archived = false;
                    session.unimportable_reason = None;
                }
            }
            self.selected_keys
                .remove(&(thread.harness, native_sid.to_string()));
        }
        if !outcome.errors.is_empty() {
            self.error_message = Some(outcome.errors.join("；"));
        } else {
            self.error_message = None;
        }
    }

    fn matches_non_engine_filters(&self, session: &DiscoveredLocalSession) -> bool {
        if self.only_current_workspace
            && let Some(ref target_ws) = self.current_workspace_path
            && !workspace_paths_match(&session.workspace_path, target_ws)
        {
            return false;
        }
        let trimmed = self.query.trim();
        if trimmed.is_empty() {
            return true;
        }
        let terms = split_search_terms(trimmed);
        let title_l = session.title.to_lowercase();
        let ws_l = session.workspace_path.to_lowercase();
        let id_l = session.external_session_id.to_lowercase();
        let engine_l = session.harness.label().to_lowercase();
        terms.iter().all(|term| {
            let t = term.to_lowercase();
            title_l.contains(&t)
                || ws_l.contains(&t)
                || id_l.contains(&t)
                || engine_l.contains(&t)
        })
    }

    pub fn filtered_indices(&self) -> Vec<usize> {
        self.sessions
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                if let Some(engine) = self.engine_filter
                    && s.harness != engine
                {
                    return false;
                }
                self.matches_non_engine_filters(s)
            })
            .map(|(i, _)| i)
            .collect()
    }

    pub fn count_for_engine(&self, engine: Option<HarnessKind>) -> usize {
        self.sessions
            .iter()
            .filter(|s| {
                if let Some(target) = engine
                    && s.harness != target
                {
                    return false;
                }
                self.matches_non_engine_filters(s)
            })
            .count()
    }

    pub fn unimported_filtered_keys(&self) -> Vec<(HarnessKind, String)> {
        self.filtered_indices()
            .into_iter()
            .filter_map(|idx| {
                let s = self.sessions.get(idx)?;
                s.is_importable().then(|| s.dedupe_key())
            })
            .collect()
    }

    pub fn all_filtered_unimported_selected(&self) -> bool {
        let keys = self.unimported_filtered_keys();
        !keys.is_empty() && keys.iter().all(|k| self.selected_keys.contains(k))
    }

    pub fn toggle_select_all_unimported(&mut self) {
        let keys = self.unimported_filtered_keys();
        if keys.is_empty() {
            return;
        }
        if keys.iter().all(|k| self.selected_keys.contains(k)) {
            for k in keys {
                self.selected_keys.remove(&k);
            }
        } else {
            for k in keys {
                self.selected_keys.insert(k);
            }
        }
    }

    pub fn toggle_selection(&mut self, harness: HarnessKind, external_session_id: &str) {
        let is_importable = self.sessions.iter().any(|s| {
            s.harness == harness
                && s.external_session_id == external_session_id
                && s.is_importable()
        });
        if !is_importable {
            return;
        }
        let key = (harness, external_session_id.to_string());
        if !self.selected_keys.remove(&key) {
            self.selected_keys.insert(key);
        }
    }

    pub fn selected_import_items(&self) -> Vec<LocalSessionImportItem> {
        self.sessions
            .iter()
            .filter(|s| s.is_importable() && self.selected_keys.contains(&s.dedupe_key()))
            .map(DiscoveredLocalSession::to_import_item)
            .collect()
    }
}

impl WorkbenchShell {
    pub fn open_import_sessions_modal(
        &mut self,
        workspace_path_filter: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cold_start_ignition.interrupt();
        self.capture_overlay_restore_focus(window, cx);
        self.new_thread_menu_open = false;
        self.add_workspace_menu_open = false;
        self.workspace_quick_menu = None;
        self.header_more_menu_open = false;
        self.workspace_context_menu = None;
        self.thread_context_menu = None;
        self.composer_menu = None;
        if self.palette.open {
            self.close_command_palette(false, window, cx);
        }

        let active_ws_path = workspace_path_filter
            .clone()
            .or_else(|| {
                self.store
                    .workspaces
                    .iter()
                    .find(|w| w.id == self.store.active_workspace_id)
                    .map(|w| w.path.clone())
            })
            .map(|p| normalize_local_workspace_path(&p))
            .filter(|p| !p.is_empty());

        self.import_sessions.open = true;
        self.import_sessions.scanning = false;
        self.import_sessions.importing = false;
        self.import_sessions.error_message = None;
        self.import_sessions.import_origin_thread_id = None;
        self.import_sessions.selected_keys.clear();
        self.import_sessions.engine_filter = None;
        self.import_sessions.query.clear();
        self.import_sessions.current_workspace_path = active_ws_path;
        self.import_sessions.only_current_workspace = workspace_path_filter.is_some()
            && self.import_sessions.current_workspace_path.is_some();

        self.import_sessions_input.update(cx, |input, cx| {
            input.set_value(String::new(), window, cx);
            input.focus(window, cx);
        });

        match self.try_dispatch_core_command(UiCommand::ScanLocalSessions { roots: None }) {
            Ok(()) => {
                if self.core_handle.is_some() {
                    self.import_sessions.scanning = true;
                }
            }
            Err(err) => {
                self.import_sessions.error_message = Some(format!("扫描指令派发失败：{err}"));
                self.show_toast(ToastTone::Error, format!("扫描本地会话失败：{err}"), cx);
            }
        }
        cx.notify();
    }

    pub fn close_import_sessions_modal(
        &mut self,
        restore_focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.import_sessions.open {
            return;
        }
        self.import_sessions.open = false;
        self.import_sessions.scanning = false;
        self.import_sessions.importing = false;
        if restore_focus {
            self.restore_overlay_focus_or_preferred(window, cx);
        }
        cx.notify();
    }

    pub fn rescan_local_sessions(&mut self, cx: &mut Context<Self>) {
        if self.import_sessions.scanning || self.import_sessions.importing {
            return;
        }
        self.import_sessions.error_message = None;
        match self.try_dispatch_core_command(UiCommand::ScanLocalSessions { roots: None }) {
            Ok(()) => {
                if self.core_handle.is_some() {
                    self.import_sessions.scanning = true;
                }
            }
            Err(err) => {
                self.import_sessions.error_message = Some(format!("重新扫描派发失败：{err}"));
                self.show_toast(ToastTone::Error, format!("重新扫描失败：{err}"), cx);
            }
        }
        cx.notify();
    }

    pub fn submit_import_selected_sessions(&mut self, cx: &mut Context<Self>) {
        if self.import_sessions.importing || self.import_sessions.scanning {
            return;
        }
        let items = self.import_sessions.selected_import_items();
        if items.is_empty() {
            self.show_toast(ToastTone::Info, "请先勾选至少一个可导入会话", cx);
            return;
        }
        self.import_sessions.error_message = None;
        let origin_tid = self.store.active_thread_id.clone();
        match self.try_dispatch_core_command(UiCommand::ImportLocalSessions { items, roots: None })
        {
            Ok(()) => {
                if self.core_handle.is_some() {
                    self.import_sessions.importing = true;
                    self.import_sessions.import_origin_thread_id = origin_tid;
                }
            }
            Err(err) => {
                self.import_sessions.importing = false;
                self.import_sessions.error_message = Some(format!("导入指令派发失败：{err}"));
                self.show_toast(ToastTone::Error, format!("导入本地会话失败：{err}"), cx);
            }
        }
        cx.notify();
    }

    pub fn open_imported_thread_from_modal(
        &mut self,
        thread_id: String,
        archived_hint: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.import_sessions.importing {
            return;
        }
        if archived_hint || self.store.is_thread_archived(&thread_id) {
            self.show_toast(
                ToastTone::Info,
                "该会话已归档，可在「设置 → 已归档」中查看或恢复",
                cx,
            );
            return;
        }
        if self.store.threads.iter().any(|t| t.id == thread_id) {
            self.close_import_sessions_modal(false, window, cx);
            self.select_thread(thread_id, None, window, cx);
            return;
        }
        if self.core_handle.is_some() {
            // Enqueue SelectThread BEFORE closing the modal or mutating local active_thread_id
            // so dispatch backpressure/errors never leave the UI in a closed/mismatched state.
            match self.try_dispatch_core_command(UiCommand::SelectThread {
                thread_id: thread_id.clone(),
                tail_limit: DEFAULT_TRANSCRIPT_PAGE_SIZE,
            }) {
                Ok(()) => {
                    self.close_import_sessions_modal(false, window, cx);
                    if self.store.active_remote_thread.is_some() {
                        self.dispatch_core_command(UiCommand::CloseRemoteThread);
                        self.store.active_remote_thread = None;
                    }
                    self.cold_start_ignition.interrupt();
                    self.store.active_thread_id = Some(thread_id);
                    self.store.focused_interaction_id = None;
                }
                Err(err) => {
                    self.import_sessions.error_message =
                        Some(format!("加载已导入会话失败：{err}"));
                    self.show_toast(ToastTone::Error, format!("加载已导入会话失败：{err}"), cx);
                }
            }
            cx.notify();
        } else {
            self.show_toast(ToastTone::Info, "未在当前会话列表中找到该条目", cx);
        }
    }
}

pub fn render_import_sessions_modal(
    theme: &GpuiTheme,
    state: &ImportSessionsModalState,
    search_input: &Entity<InputState>,
    viewport_width: f32,
    viewport_height: f32,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let modal_w = (viewport_width - 48.0).clamp(480.0, 780.0);
    let modal_max_h = (viewport_height - 72.0).clamp(360.0, 640.0);

    let filtered_indices = state.filtered_indices();
    let total_count = state.sessions.len();
    let importable_total = state.sessions.iter().filter(|s| s.is_importable()).count();
    let filtered_importable_count = state.unimported_filtered_keys().len();
    let all_unimported_selected = state.all_filtered_unimported_selected();
    let selected_count = state.selected_keys.len();
    let has_current_ws = state.current_workspace_path.is_some();
    let current_ws_tooltip = state
        .current_workspace_path
        .clone()
        .unwrap_or_else(|| "当前无活跃工作区".to_string());

    let engine_tabs: [(Option<HarnessKind>, &'static str); 4] = [
        (None, "全部"),
        (Some(HarnessKind::Codex), "Codex"),
        (Some(HarnessKind::Agy), "agy"),
        (Some(HarnessKind::Pi), "Pi"),
    ];

    div()
        .id("import-sessions-modal-backdrop")
        .absolute()
        .inset_0()
        .occlude()
        .bg(theme.scrim)
        .flex()
        .items_center()
        .justify_center()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, window, cx| {
                cx.stop_propagation();
                if !this.import_sessions.importing {
                    this.close_import_sessions_modal(true, window, cx);
                }
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(|_, _, _, cx| {
                cx.stop_propagation();
            }),
        )
        .child(
            div()
                .id("import-sessions-modal-card")
                .w(px(modal_w))
                .max_h(px(modal_max_h))
                .rounded(theme.r_shell)
                .bg(theme.floating)
                .border_1()
                .border_color(theme.line_strong)
                .shadow(theme.sh_floating.clone())
                .flex()
                .flex_col()
                .overflow_hidden()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_mouse_down(MouseButton::Right, |_, _, cx| {
                    cx.stop_propagation();
                })
                // Header
                .child(
                    div()
                        .px(px(16.))
                        .py(px(12.))
                        .border_b_1()
                        .border_color(theme.line)
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .min_w(px(0.))
                                .child(
                                    svg()
                                        .path(IconName::Inbox.path())
                                        .size(px(16.))
                                        .text_color(theme.brand)
                                        .flex_shrink_0(),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.ui_sm_size))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.text)
                                        .child("扫描并导入本地会话"),
                                )
                                .child(
                                    div()
                                        .px(px(7.))
                                        .py(px(2.))
                                        .rounded(theme.r_chip)
                                        .bg(theme.inset)
                                        .border_1()
                                        .border_color(theme.line)
                                        .text_size(theme.fonts.meta())
                                        .text_color(theme.text_muted)
                                        .child(if state.scanning {
                                            "正在只读扫描…".to_string()
                                        } else {
                                            format!(
                                                "共 {total_count} 个 · 可导入 {importable_total} 个"
                                            )
                                        }),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .id("btn-import-sessions-rescan")
                                        .h(px(28.))
                                        .px(px(9.))
                                        .rounded(theme.r_control)
                                        .bg(theme.raised)
                                        .border_1()
                                        .border_color(theme.line)
                                        .flex()
                                        .items_center()
                                        .gap(px(5.))
                                        .text_size(theme.fonts.caption())
                                        .text_color(if state.scanning || state.importing {
                                            theme.text_faint
                                        } else {
                                            theme.text
                                        })
                                        .when(!(state.scanning || state.importing), |el| {
                                            el.cursor_pointer()
                                                .hover(|s| s.bg(theme.hover))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.rescan_local_sessions(cx);
                                                }))
                                        })
                                        .child(
                                            svg()
                                                .path(IconName::RotateCcw.path())
                                                .size(px(12.))
                                                .text_color(if state.scanning || state.importing {
                                                    theme.text_faint
                                                } else {
                                                    theme.text_muted
                                                }),
                                        )
                                        .child("重新扫描"),
                                )
                                .child(
                                    div()
                                        .id("btn-import-sessions-close")
                                        .size(px(28.))
                                        .rounded(theme.r_control)
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_color(if state.importing {
                                            theme.text_faint
                                        } else {
                                            theme.text_muted
                                        })
                                        .when(!state.importing, |el| {
                                            el.cursor_pointer()
                                                .hover(|s| s.bg(theme.hover).text_color(theme.text))
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.close_import_sessions_modal(
                                                        true, window, cx,
                                                    );
                                                }))
                                        })
                                        .child(
                                            svg()
                                                .path(IconName::X.path())
                                                .size(px(14.))
                                                .text_color(if state.importing {
                                                    theme.text_faint
                                                } else {
                                                    theme.text_muted
                                                }),
                                        ),
                                ),
                        ),
                )
                // Filter bar
                .child(
                    div()
                        .px(px(16.))
                        .py(px(10.))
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
                                .flex_wrap()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(4.))
                                        .children(engine_tabs.into_iter().map(|(eng, label)| {
                                            let active = state.engine_filter == eng;
                                            let cnt = state.count_for_engine(eng);
                                            let tab_id = match eng {
                                                None => "btn-import-filter-all",
                                                Some(HarnessKind::Codex) => {
                                                    "btn-import-filter-codex"
                                                }
                                                Some(HarnessKind::Agy) => "btn-import-filter-agy",
                                                Some(HarnessKind::Pi) => "btn-import-filter-pi",
                                            };
                                            div()
                                                .id(tab_id)
                                                .h(px(26.))
                                                .px(px(9.))
                                                .rounded(theme.r_chip)
                                                .bg(if active {
                                                    theme.accent_soft
                                                } else {
                                                    theme.inset
                                                })
                                                .border_1()
                                                .border_color(if active {
                                                    theme.brand
                                                } else {
                                                    theme.line
                                                })
                                                .cursor_pointer()
                                                .hover(|s| {
                                                    if active {
                                                        s
                                                    } else {
                                                        s.bg(theme.hover)
                                                    }
                                                })
                                                .flex()
                                                .items_center()
                                                .gap(px(5.))
                                                .text_size(theme.fonts.caption())
                                                .text_color(if active {
                                                    theme.brand
                                                } else {
                                                    theme.text_muted
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.import_sessions.engine_filter = eng;
                                                    cx.notify();
                                                }))
                                                .child(label)
                                                .child(
                                                    div()
                                                        .text_size(theme.fonts.meta())
                                                        .text_color(if active {
                                                            theme.brand
                                                        } else {
                                                            theme.text_faint
                                                        })
                                                        .child(cnt.to_string()),
                                                )
                                        })),
                                )
                                .child(
                                    div()
                                        .id("btn-import-filter-current-ws")
                                        .h(px(26.))
                                        .px(px(9.))
                                        .rounded(theme.r_chip)
                                        .bg(if state.only_current_workspace {
                                            theme.accent_soft
                                        } else {
                                            theme.inset
                                        })
                                        .border_1()
                                        .border_color(if state.only_current_workspace {
                                            theme.brand
                                        } else {
                                            theme.line
                                        })
                                        .flex()
                                        .items_center()
                                        .gap(px(5.))
                                        .text_size(theme.fonts.caption())
                                        .text_color(if !has_current_ws {
                                            theme.text_faint
                                        } else if state.only_current_workspace {
                                            theme.brand
                                        } else {
                                            theme.text_muted
                                        })
                                        .tooltip(move |window, cx| {
                                            Tooltip::new(format!(
                                                "仅显示当前工作区的会话：{current_ws_tooltip}"
                                            ))
                                            .build(window, cx)
                                        })
                                        .when(has_current_ws, |el| {
                                            el.cursor_pointer().on_click(cx.listener(
                                                |this, _, _, cx| {
                                                    this.import_sessions.only_current_workspace =
                                                        !this
                                                            .import_sessions
                                                            .only_current_workspace;
                                                    cx.notify();
                                                },
                                            ))
                                        })
                                        .child(
                                            svg()
                                                .path(if state.only_current_workspace {
                                                    IconName::SquareCheck.path()
                                                } else {
                                                    IconName::Square.path()
                                                })
                                                .size(px(12.))
                                                .text_color(if !has_current_ws {
                                                    theme.text_faint
                                                } else if state.only_current_workspace {
                                                    theme.brand
                                                } else {
                                                    theme.text_muted
                                                }),
                                        )
                                        .child("仅当前工作区"),
                                ),
                        )
                        // Search input (>= 15 DIP prose/ui size) + select-all bar
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .h(px(34.))
                                        .px(px(9.))
                                        .rounded(theme.r_control)
                                        .bg(theme.inset)
                                        .border_1()
                                        .border_color(theme.line_strong)
                                        .flex()
                                        .items_center()
                                        .gap(px(6.))
                                        .child(
                                            svg()
                                                .path(IconName::Search.path())
                                                .size(px(14.))
                                                .text_color(theme.text_muted)
                                                .flex_shrink_0(),
                                        )
                                        .child(
                                            div().flex_1().min_w(px(0.)).child(
                                                Input::new(search_input)
                                                    .appearance(false)
                                                    .bordered(false)
                                                    .text_size(px(theme.typo.ui_size)),
                                            ),
                                        ),
                                )
                                .child(
                                    div()
                                        .id("btn-import-toggle-select-all")
                                        .h(px(34.))
                                        .px(px(10.))
                                        .rounded(theme.r_control)
                                        .bg(theme.raised)
                                        .border_1()
                                        .border_color(theme.line)
                                        .flex()
                                        .items_center()
                                        .gap(px(5.))
                                        .text_size(theme.fonts.caption())
                                        .text_color(
                                            if filtered_importable_count == 0 || state.importing {
                                                theme.text_faint
                                            } else {
                                                theme.text
                                            },
                                        )
                                        .when(
                                            filtered_importable_count > 0 && !state.importing,
                                            |el| {
                                                el.cursor_pointer()
                                                    .hover(|s| s.bg(theme.hover))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.import_sessions
                                                            .toggle_select_all_unimported();
                                                        cx.notify();
                                                    }))
                                            },
                                        )
                                        .child(
                                            svg()
                                                .path(if all_unimported_selected {
                                                    IconName::SquareCheck.path()
                                                } else {
                                                    IconName::Square.path()
                                                })
                                                .size(px(13.))
                                                .text_color(
                                                    if filtered_importable_count == 0
                                                        || state.importing
                                                    {
                                                        theme.text_faint
                                                    } else if all_unimported_selected {
                                                        theme.brand
                                                    } else {
                                                        theme.text_muted
                                                    },
                                                ),
                                        )
                                        .child(if all_unimported_selected {
                                            format!("取消全选 ({filtered_importable_count})")
                                        } else {
                                            format!("全选未导入 ({filtered_importable_count})")
                                        }),
                                ),
                        ),
                )
                // Optional skipped corrupt files notice
                .when(state.skipped_count > 0, |card| {
                    let tooltip_detail = if state.skipped_samples.is_empty() {
                        "损坏或空会话文件已被安全跳过".to_string()
                    } else {
                        state.skipped_samples.join("\n")
                    };
                    card.child(
                        div()
                            .id("import-sessions-skipped-notice")
                            .px(px(16.))
                            .py(px(6.))
                            .bg(theme.inset)
                            .border_b_1()
                            .border_color(theme.line)
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_size(theme.fonts.meta())
                            .text_color(theme.caution)
                            .tooltip(move |window, cx| {
                                Tooltip::new(tooltip_detail.clone()).build(window, cx)
                            })
                            .child(
                                svg()
                                    .path(IconName::CircleAlert.path())
                                    .size(px(12.))
                                    .text_color(theme.caution)
                                    .flex_shrink_0(),
                            )
                            .child(format!(
                                "已安全跳过 {} 个损坏、空或无法解析的外部文件（只读扫描未修改任何源文件）",
                                state.skipped_count
                            )),
                    )
                })
                // Scrollable session list
                .child(
                    div()
                        .id("import-sessions-list-scroll")
                        .track_scroll(&state.scroll_handle)
                        .flex_1()
                        .min_h(px(180.))
                        .overflow_y_scroll()
                        .px(px(12.))
                        .py(px(8.))
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .when(state.scanning && state.sessions.is_empty(), |list| {
                            list.child(
                                div()
                                    .py(px(48.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(theme.fonts.caption())
                                    .text_color(theme.text_muted)
                                    .child("正在只读扫描 Codex / agy / Pi 本地会话目录…"),
                            )
                        })
                        .when(!state.scanning && filtered_indices.is_empty(), |list| {
                            list.child(
                                div()
                                    .py(px(48.))
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .justify_center()
                                    .gap(px(4.))
                                    .child(
                                        div()
                                            .text_size(theme.fonts.caption())
                                            .text_color(theme.text_muted)
                                            .child(if total_count == 0 {
                                                "未在本机默认目录发现可导入的历史会话"
                                            } else {
                                                "当前筛选条件下没有匹配的本地会话"
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme.fonts.meta())
                                            .text_color(theme.text_faint)
                                            .child("扫描路径：~/.codex/sessions · ~/.gemini/antigravity-cli · ~/.pi/agent/sessions"),
                                    ),
                            )
                        })
                        .when(!filtered_indices.is_empty(), |list| {
                            let importing = state.importing;
                            list.children(filtered_indices.into_iter().filter_map(|idx| {
                                let session = state.sessions.get(idx)?;
                                let key = session.dedupe_key();
                                let selected = state.selected_keys.contains(&key);
                                let already_imported = session.already_imported;
                                let archived_hint = session.existing_thread_archived;
                                let existing_tid = session.existing_thread_id.clone();
                                let unimportable_reason = session.unimportable_reason.clone();
                                let importable = session.is_importable();
                                let harness = session.harness;
                                let ext_id = session.external_session_id.clone();
                                let title = session.title.clone();
                                let ws_display = if session.workspace_path.is_empty() {
                                    "（缺少工作区路径，无法自动归属）".to_string()
                                } else {
                                    session.workspace_path.clone()
                                };
                                let msg_label = format!("{} 条消息", session.message_count);
                                let updated_label = session.updated_label.clone();

                                Some(
                                    div()
                                        .id(SharedString::from(format!(
                                            "import-session-row-{}-{idx}",
                                            harness.code()
                                        )))
                                        .px(px(10.))
                                        .py(px(8.))
                                        .rounded(theme.r_control)
                                        .bg(if selected {
                                            theme.accent_soft
                                        } else if already_imported || !importable {
                                            theme.inset
                                        } else {
                                            theme.raised
                                        })
                                        .border_1()
                                        .border_color(if selected {
                                            theme.brand
                                        } else {
                                            theme.line
                                        })
                                        .flex()
                                        .items_center()
                                        .gap(px(10.))
                                        .when(importable && !importing, |row| {
                                            row.cursor_pointer()
                                                .hover(|s| {
                                                    if selected {
                                                        s
                                                    } else {
                                                        s.bg(theme.hover)
                                                    }
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.import_sessions
                                                        .toggle_selection(harness, &ext_id);
                                                    cx.notify();
                                                }))
                                        })
                                        .when(
                                            already_imported
                                                && existing_tid.is_some()
                                                && !importing,
                                            |row| {
                                                let tid = existing_tid.clone().unwrap_or_default();
                                                row.cursor_pointer()
                                                    .hover(|s| s.bg(theme.hover))
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.open_imported_thread_from_modal(
                                                                tid.clone(),
                                                                archived_hint,
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                            },
                                        )
                                        // Checkbox / imported / unimportable indicator
                                        .child(
                                            div()
                                                .size(px(18.))
                                                .flex_shrink_0()
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .text_color(if already_imported {
                                                    theme.good
                                                } else if !importable {
                                                    theme.text_faint
                                                } else if selected {
                                                    theme.brand
                                                } else {
                                                    theme.text_muted
                                                })
                                                .child(
                                                    svg()
                                                        .path(if already_imported {
                                                            IconName::CircleCheck.path()
                                                        } else if !importable {
                                                            IconName::CircleAlert.path()
                                                        } else if selected {
                                                            IconName::SquareCheck.path()
                                                        } else {
                                                            IconName::Square.path()
                                                        })
                                                        .size(px(15.))
                                                        .text_color(if already_imported {
                                                            theme.good
                                                        } else if !importable {
                                                            theme.text_faint
                                                        } else if selected {
                                                            theme.brand
                                                        } else {
                                                            theme.text_muted
                                                        }),
                                                ),
                                        )
                                        // Engine badge
                                        .child(render_engine_badge(theme, harness))
                                        // Main info column
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w(px(0.))
                                                .flex()
                                                .flex_col()
                                                .gap(px(2.))
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .gap(px(6.))
                                                        .min_w(px(0.))
                                                        .child(
                                                            div()
                                                                .flex_1()
                                                                .min_w(px(0.))
                                                                .truncate()
                                                                .text_size(theme.fonts.caption())
                                                                .font_weight(
                                                                    gpui::FontWeight::MEDIUM,
                                                                )
                                                                .text_color(
                                                                    if already_imported
                                                                        || !importable
                                                                    {
                                                                        theme.text_muted
                                                                    } else {
                                                                        theme.text
                                                                    },
                                                                )
                                                                .child(title),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .truncate()
                                                        .text_size(theme.fonts.meta())
                                                        .text_color(theme.text_faint)
                                                        .child(ws_display),
                                                ),
                                        )
                                        // Right metadata column
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .flex()
                                                .flex_col()
                                                .items_end()
                                                .gap(px(2.))
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .gap(px(6.))
                                                        .when(already_imported, |meta| {
                                                            meta.child(
                                                                div()
                                                                    .px(px(6.))
                                                                    .py(px(1.))
                                                                    .rounded(theme.r_chip)
                                                                    .bg(theme.inset)
                                                                    .border_1()
                                                                    .border_color(if archived_hint {
                                                                        theme.line_strong
                                                                    } else {
                                                                        theme.good
                                                                    })
                                                                    .text_size(theme.fonts.meta())
                                                                    .text_color(if archived_hint {
                                                                        theme.text_muted
                                                                    } else {
                                                                        theme.good
                                                                    })
                                                                    .child(if archived_hint {
                                                                        "已导入 · 已归档"
                                                                    } else {
                                                                        "已导入 · 打开"
                                                                    }),
                                                            )
                                                        })
                                                        .when_some(
                                                            unimportable_reason,
                                                            |meta, reason| {
                                                                meta.child(
                                                                    div()
                                                                        .px(px(6.))
                                                                        .py(px(1.))
                                                                        .rounded(theme.r_chip)
                                                                        .bg(theme.inset)
                                                                        .border_1()
                                                                        .border_color(theme.line)
                                                                        .text_size(
                                                                            theme.fonts.meta(),
                                                                        )
                                                                        .text_color(
                                                                            theme.text_faint,
                                                                        )
                                                                        .child(reason),
                                                                )
                                                            },
                                                        )
                                                        .child(
                                                            div()
                                                                .text_size(theme.fonts.meta())
                                                                .text_color(theme.text_muted)
                                                                .child(msg_label),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(theme.fonts.meta())
                                                        .text_color(theme.text_faint)
                                                        .child(updated_label),
                                                ),
                                        ),
                                )
                            }))
                        }),
                )
                // Footer
                .child(
                    div()
                        .px(px(16.))
                        .py(px(10.))
                        .border_t_1()
                        .border_color(theme.line)
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(theme.fonts.meta())
                                .text_color(if state.error_message.is_some() {
                                    theme.bad
                                } else {
                                    theme.text_muted
                                })
                                .child(
                                    state.error_message.clone().unwrap_or_else(|| {
                                        if state.importing {
                                            "正在将选中会话与历史消息写入本地 SQLite…".to_string()
                                        } else if selected_count > 0 {
                                            format!(
                                                "已选择 {selected_count} 个可导入会话，导入后将保留原生会话 ID 支持直接续聊"
                                            )
                                        } else {
                                            "导入按「引擎 + 原生会话 ID」幂等防重，绝不修改外部源文件"
                                                .to_string()
                                        }
                                    }),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .id("btn-import-sessions-cancel")
                                        .h(px(30.))
                                        .px(px(12.))
                                        .rounded(theme.r_control)
                                        .bg(theme.raised)
                                        .border_1()
                                        .border_color(theme.line)
                                        .flex()
                                        .items_center()
                                        .text_size(theme.fonts.caption())
                                        .text_color(if state.importing {
                                            theme.text_faint
                                        } else {
                                            theme.text
                                        })
                                        .when(!state.importing, |el| {
                                            el.cursor_pointer()
                                                .hover(|s| s.bg(theme.hover))
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.close_import_sessions_modal(
                                                        true, window, cx,
                                                    );
                                                }))
                                        })
                                        .child("关闭"),
                                )
                                .child(
                                    div()
                                        .id("btn-import-sessions-confirm")
                                        .h(px(30.))
                                        .px(px(14.))
                                        .rounded(theme.r_control)
                                        .bg(if selected_count > 0 && !state.importing {
                                            theme.brand
                                        } else {
                                            theme.inset
                                        })
                                        .border_1()
                                        .border_color(if selected_count > 0 && !state.importing {
                                            theme.brand
                                        } else {
                                            theme.line
                                        })
                                        .flex()
                                        .items_center()
                                        .text_size(theme.fonts.caption())
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(if selected_count > 0 && !state.importing {
                                            theme.brand_fg
                                        } else {
                                            theme.text_faint
                                        })
                                        .when(selected_count > 0 && !state.importing, |btn| {
                                            btn.cursor_pointer()
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.submit_import_selected_sessions(cx);
                                                }))
                                        })
                                        .child(if state.importing {
                                            "导入中…".to_string()
                                        } else if selected_count > 0 {
                                            format!("导入已选 ({selected_count})")
                                        } else {
                                            "导入已选".to_string()
                                        }),
                                ),
                        ),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::palette::{
        PALETTE_COMMANDS, PaletteCommandKind, filter_palette_commands,
    };
    use crate::layout::view::{
        GlobalShortcutDecision, ShellShortcutGuard, decide_global_shell_shortcut,
    };
    use gpui::Modifiers;
    use workbench_core::model::{ThreadSummary, WorkbenchStore, WorkspaceProject};

    fn sample_discovered(
        harness: HarnessKind,
        id: &str,
        title: &str,
        ws: &str,
        already_imported: bool,
        unimportable_reason: Option<&str>,
    ) -> DiscoveredLocalSession {
        DiscoveredLocalSession {
            harness,
            external_session_id: id.to_string(),
            title: title.to_string(),
            workspace_path: ws.to_string(),
            updated_at_ms: 1_790_000_000_000,
            updated_label: "5 分钟前".to_string(),
            message_count: if unimportable_reason.is_some() { 0 } else { 6 },
            source_path: Some(format!("/tmp/{id}.jsonl")),
            model_id: None,
            thinking_level: None,
            already_imported,
            existing_thread_id: already_imported.then(|| format!("thr-{id}")),
            existing_thread_archived: false,
            unimportable_reason: unimportable_reason.map(str::to_string),
        }
    }

    #[test]
    fn wo_006_import_modal_filters_unimportable_and_select_all_unimported() {
        let mut state = ImportSessionsModalState::default();
        state.current_workspace_path = Some("/workspace/alpha".to_string());
        state.apply_scan_summary(LocalSessionScanSummary {
            sessions: vec![
                sample_discovered(
                    HarnessKind::Codex,
                    "codex-1",
                    "修复登录鉴权",
                    "/workspace/alpha",
                    false,
                    None,
                ),
                sample_discovered(
                    HarnessKind::Agy,
                    "agy-1",
                    "排查渲染卡顿",
                    "/workspace/alpha",
                    true,
                    None,
                ),
                sample_discovered(
                    HarnessKind::Pi,
                    "pi-1",
                    "重构 SQLite 索引",
                    "/workspace/beta",
                    false,
                    None,
                ),
                sample_discovered(
                    HarnessKind::Agy,
                    "agy-empty",
                    "无正文占位",
                    "/workspace/alpha",
                    false,
                    Some("无有效对话正文，暂不可导入"),
                ),
            ],
            skipped_count: 1,
            skipped_samples: vec!["bad.jsonl".to_string()],
        });

        assert_eq!(state.filtered_indices().len(), 4);
        assert_eq!(state.count_for_engine(None), 4);
        assert_eq!(state.count_for_engine(Some(HarnessKind::Codex)), 1);
        assert_eq!(state.count_for_engine(Some(HarnessKind::Agy)), 2);
        assert_eq!(state.count_for_engine(Some(HarnessKind::Pi)), 1);

        // Already-imported and unimportable items cannot be selected.
        state.toggle_selection(HarnessKind::Agy, "agy-1");
        state.toggle_selection(HarnessKind::Agy, "agy-empty");
        assert!(state.selected_keys.is_empty());

        // Select-all selects only importable unimported items in the current filter.
        state.toggle_select_all_unimported();
        assert_eq!(state.selected_keys.len(), 2);
        assert!(state.all_filtered_unimported_selected());

        // Second toggle unselects them.
        state.toggle_select_all_unimported();
        assert!(state.selected_keys.is_empty());

        // Filter by current workspace + keyword.
        state.only_current_workspace = true;
        assert_eq!(state.filtered_indices().len(), 3);
        state.query = "登录".to_string();
        assert_eq!(state.filtered_indices(), vec![0]);

        state.toggle_select_all_unimported();
        let items = state.selected_import_items();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].external_session_id, "codex-1");

        // Applying import outcome marks the imported session as already_imported and clears selection.
        let imported_thread = ThreadSummary {
            id: "thr-new-1".to_string(),
            workspace_id: "ws-1".to_string(),
            title: "修复登录鉴权".to_string(),
            harness: HarnessKind::Codex,
            native_session_id: Some("codex-1".to_string()),
            model_id: None,
            thinking_level: None,
            state: workbench_core::model::ThreadRunState::Idle,
            updated_label: "刚刚".to_string(),
            updated_at_ms: 1_790_000_000_000,
            turn_metrics: workbench_core::model::TurnMetrics::empty(),
            pending_interactions: Vec::new(),
            transcript: Vec::new(),
            archived_history_pages: Vec::new(),
            total_transcript_items: 6,
            earliest_loaded_seq: None,
            latest_loaded_seq: None,
            has_older_history: false,
            has_newer_history: false,
            transcript_loaded: false,
            turn_changes: Vec::new(),
            has_unread_changes: false,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            permission_mode: None,
        };
        state.apply_import_outcome(&LocalSessionImportOutcome {
            imported_count: 1,
            skipped_duplicate_count: 0,
            failed_count: 0,
            created_workspaces: Vec::new(),
            workspaces: vec![WorkspaceProject::from_local_path("ws-1", "/workspace/alpha")],
            imported_threads: vec![imported_thread.clone()],
            errors: Vec::new(),
        });
        assert!(state.sessions[0].already_imported);
        assert_eq!(
            state.sessions[0].existing_thread_id.as_deref(),
            Some("thr-new-1")
        );
        assert!(state.selected_keys.is_empty());

        // Regression (R-006 P1-2 + round-2 #6): persistence-backed empty store immediately surfaces
        // newly imported older threads in sidebar `filtered_workspace_groups()` and preserves them
        // even when a subsequent unfiltered page-0 refresh only returns newer threads.
        let mut store = WorkbenchStore::empty_for_persistence();
        assert!(store.filtered_workspace_groups().is_empty());
        let mut older_imported = imported_thread.clone();
        older_imported.id = "thr-older-imported".to_string();
        older_imported.updated_at_ms = 1_700_000_000_000;
        store.apply_local_sessions_imported(
            vec![WorkspaceProject::from_local_path("ws-1", "/workspace/alpha")],
            vec![older_imported],
        );
        let groups = store.filtered_workspace_groups();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].threads.len(), 1);
        assert_eq!(groups[0].threads[0].id, "thr-older-imported");

        // Simulate page-0 SQLite refresh containing only a newer thread (not `thr-older-imported`).
        let mut newer_thread = imported_thread;
        newer_thread.id = "thr-newer-page0".to_string();
        newer_thread.updated_at_ms = 1_800_000_000_000;
        store.apply_search_page(
            workbench_core::model::ThreadSearchPage {
                query: String::new(),
                inbox_only: false,
                page: 0,
                page_size: 50,
                total_matches: 2,
                has_more: true,
                threads: vec![newer_thread],
                results: Vec::new(),
            },
            false,
        );
        let groups_after_refresh = store.filtered_workspace_groups();
        let visible_ids: Vec<&str> = groups_after_refresh
            .iter()
            .flat_map(|g| g.threads.iter().map(|t| t.id.as_str()))
            .collect();
        assert!(visible_ids.contains(&"thr-newer-page0"));
        assert!(
            visible_ids.contains(&"thr-older-imported"),
            "older newly imported thread must remain visible after page-0 refresh: {visible_ids:?}"
        );
    }

    #[test]
    fn wo_006_palette_and_shortcut_guard_cover_import_modal() {
        assert!(
            PALETTE_COMMANDS
                .iter()
                .any(|c| c.kind == PaletteCommandKind::ImportLocalSessions)
        );
        let matched = filter_palette_commands("> 扫描 导入");
        assert!(
            matched
                .iter()
                .any(|c| c.kind == PaletteCommandKind::ImportLocalSessions)
        );

        let guard = ShellShortcutGuard {
            import_sessions_open: true,
            ..Default::default()
        };
        let ctrl = Modifiers {
            control: true,
            ..Default::default()
        };
        assert_eq!(
            decide_global_shell_shortcut("k", &ctrl, guard),
            GlobalShortcutDecision::Blocked
        );
        assert_eq!(
            decide_global_shell_shortcut("n", &ctrl, guard),
            GlobalShortcutDecision::Blocked
        );
    }

    #[test]
    fn wo053_workspace_paths_match_normalizes_windows_separators_and_case() {
        // Windows semantics: `/` vs `\`, trailing separator, and ASCII drive/dir casing all match.
        assert!(workspace_paths_match_with_platform(
            "C:/Users/me/repo",
            r"c:\Users\me\repo\",
            true
        ));
        assert!(workspace_paths_match_with_platform(
            "C:/Users/me/repo/",
            r"C:\users\ME\Repo",
            true
        ));
        assert!(workspace_paths_match_with_platform("C:/", r"c:\", true));
        assert!(!workspace_paths_match_with_platform(
            "C:/Users/me/repo",
            r"C:\Users\me\repo2",
            true
        ));
        assert!(!workspace_paths_match_with_platform("", r"C:\Users\me\repo", true));

        // Unix semantics: case-sensitive and no slash rewriting.
        assert!(workspace_paths_match_with_platform(
            "/workspace/alpha/",
            "/workspace/alpha",
            false
        ));
        assert!(!workspace_paths_match_with_platform(
            "/workspace/Alpha",
            "/workspace/alpha",
            false
        ));

        #[cfg(windows)]
        {
            let mut state = ImportSessionsModalState::default();
            state.current_workspace_path = Some(r"c:\Users\me\repo\".to_string());
            state.only_current_workspace = true;
            state.apply_scan_summary(LocalSessionScanSummary {
                sessions: vec![
                    sample_discovered(
                        HarnessKind::Agy,
                        "agy-win-slash",
                        "正斜杠工作区会话",
                        "C:/Users/me/repo",
                        false,
                        None,
                    ),
                    sample_discovered(
                        HarnessKind::Agy,
                        "agy-win-other",
                        "其他工作区会话",
                        "C:/Users/me/repo2",
                        false,
                        None,
                    ),
                ],
                skipped_count: 0,
                skipped_samples: Vec::new(),
            });
            assert_eq!(state.filtered_indices(), vec![0]);
        }
    }
}
