//! Right-panel "文件" tab: local-only single-level lazy workspace file tree, bounded read-only
//! preview (`TextView` for Markdown & `syntect`-highlighted code), right-click `@` path citation,
//! and V3-11 inline annotation reuse (`V3-17`).
//!
//! Strictly read-only, strictly local workspace (remote host threads are hard-blocked), zero
//! recursive full-repo scanning, and zero filesystem watchers.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use gpui::{
    App, AppContext as _, Context, Entity, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Task, WeakEntity, Window, div, point,
    prelude::FluentBuilder as _, px, svg,
};
use gpui_base::TextSelection;
use gpui_component::list::ListItem;
use gpui_component::menu::PopupMenuItem;
use gpui_component::text::{CaretAffinity, RangeHighlight, TextView, TextViewState};
use gpui_component::tree::{TreeItem, TreeState, tree};
use gpui_kit_assets::IconName;
use workbench_core::model::{
    DraftAnnotation, FilePreviewContent, FilePreviewDocument, FileTreeNodeKind,
    REMOTE_FILE_BROWSE_BLOCKED_MESSAGE, ThreadSummary, TranscriptItem, WorkspaceDirListing,
    format_file_size_label,
};

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;
use crate::thread::annotations::AnnotatableSelection;
use workbench_core::theme::SignalPriority;

use workbench_core::model::UnifiedDiffFile;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum GitGroup {
    Conflict,
    Unstaged,
    Staged,
    Untracked,
}

impl GitGroup {
    pub const ALL: [Self; 4] = [
        Self::Conflict,
        Self::Unstaged,
        Self::Staged,
        Self::Untracked,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Conflict => "冲突",
            Self::Unstaged => "未暂存",
            Self::Staged => "已暂存",
            Self::Untracked => "未跟踪",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GitRow {
    pub group: GitGroup,
    pub path: String,
    pub status: char,
}

#[derive(Debug, PartialEq)]
pub(crate) struct GitSnapshot {
    pub root: String,
    pub base: String,
    pub rows: Vec<GitRow>,
    pub patch: Option<Result<UnifiedDiffFile, String>>,
}

fn git(root: &str, args: &[&str]) -> Result<String, String> {
    let mut cmd = std::process::Command::new("git");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let out = cmd
        .current_dir(root)
        .args(["--no-optional-locks", "--literal-pathspecs"])
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
    }
    String::from_utf8(out.stdout).map_err(|_| "无法以 UTF-8 读取 Git 输出".into())
}

fn relative_path(path: &str) -> bool {
    !path.is_empty()
        && std::path::Path::new(path)
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
}

// -z leaves spaces, quotes and Unicode literal. --no-renames gives one path per record.
fn parse_status(raw: &str) -> Result<Vec<GitRow>, String> {
    use GitGroup::*;
    let mut rows = Vec::new();
    for rec in raw.split_terminator('\0') {
        let (xy, path) = rec.split_at_checked(3).ok_or("Git 状态记录不完整")?;
        if !relative_path(path) || !xy.ends_with(' ') {
            return Err("Git 路径无效".into());
        }
        let mut push = |group, status| {
            rows.push(GitRow {
                group,
                status,
                path: path.into(),
            })
        };
        match &xy[..2] {
            "??" => push(Untracked, '?'),
            "DD" | "AU" | "UD" | "UA" | "DU" | "AA" | "UU" => push(Conflict, 'U'),
            _ => {
                let x = xy.as_bytes()[0] as char;
                let y = xy.as_bytes()[1] as char;
                if y != ' ' {
                    push(Unstaged, y);
                }
                if x != ' ' {
                    push(Staged, x);
                }
            }
        }
    }
    rows.sort_by_key(|r| r.group);
    Ok(rows)
}

pub(crate) fn git_base(root: &str) -> Result<String, String> {
    // An unborn branch has an empty baseline, but a missing repository is an error.
    git(root, &["rev-parse", "--verify", "HEAD"])
        .map(|s| s.trim().into())
        .or_else(|_| git(root, &["symbolic-ref", "HEAD"]).map(|s| format!("空树 · {}", s.trim())))
}

pub(crate) fn git_patch(
    root: &str,
    group: GitGroup,
    path: &str,
) -> Result<UnifiedDiffFile, String> {
    if !relative_path(path) {
        return Err("无效的相对路径".into());
    }
    let raw = if group == GitGroup::Untracked {
        if git(
            root,
            &[
                "ls-files",
                "--others",
                "--exclude-standard",
                "-z",
                "--",
                path,
            ],
        )?
        .trim_end_matches('\0')
            != path
        {
            return Err("文件已移出未跟踪分组".into());
        }
        let full = std::path::Path::new(root).join(path);
        let meta = full.symlink_metadata().map_err(|e| e.to_string())?;
        if !meta.is_file()
            || meta.len() > 2 * 1024 * 1024
            || !full.canonicalize().map_err(|e| e.to_string())?.starts_with(
                std::path::Path::new(root)
                    .canonicalize()
                    .map_err(|e| e.to_string())?,
            )
        {
            return Err("仅预览工作树内不超过 2 MiB 的普通文本文件".into());
        }
        let text = std::fs::read_to_string(full).map_err(|e| e.to_string())?;
        if text.contains('\0') {
            return Err("二进制文件无法按行预览".into());
        }
        let mut raw = format!("@@ -0,0 +1,{} @@\n", text.lines().count());
        for line in text.lines() {
            raw.push('+');
            raw.push_str(line);
            raw.push('\n');
        }
        raw
    } else {
        let mut args = vec![
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--unified=3",
        ];
        match group {
            GitGroup::Staged => args.push("--cached"),
            GitGroup::Conflict => args.push("--ours"),
            _ => {}
        }
        args.extend(["--", path]);
        let output = git(root, &args)?;
        let start = output
            .match_indices("@@ ")
            .find(|(i, _)| *i == 0 || output.as_bytes()[i - 1] == b'\n')
            .map(|(i, _)| i)
            .ok_or("没有可显示的文本差异，请刷新状态")?;
        output[start..].to_string()
    };
    Ok(UnifiedDiffFile::from_unified_diff(path, &raw, false))
}

pub(crate) fn git_snapshot(dir: &str, selected: Option<&GitRow>) -> Result<GitSnapshot, String> {
    let root = git(dir, &["rev-parse", "--show-toplevel"])?
        .trim_end_matches(['\n', '\r'])
        .to_owned();
    let base = git_base(&root)?;
    let rows = parse_status(&git(
        &root,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=all",
        ],
    )?)?;
    let patch = selected.map(|row| {
        if rows
            .iter()
            .any(|r| r.group == row.group && r.path == row.path)
        {
            git_patch(&root, row.group, &row.path)
        } else {
            Err("文件状态已改变，请返回列表".into())
        }
    });
    Ok(GitSnapshot {
        root,
        base,
        rows,
        patch,
    })
}

const LAZY_PLACEHOLDER_PREFIX: &str = "__wb_lazy__:";
const EMPTY_PLACEHOLDER_PREFIX: &str = "__wb_empty__:";

/// Cached read-only preview document and its GPUI `TextViewState` entity (`V3-17`).
pub struct CachedFilePreview {
    pub doc: FilePreviewDocument,
    pub text_view: Option<Entity<TextViewState>>,
    pub applied_highlight_sig: Vec<(usize, usize, u8)>,
}

impl CachedFilePreview {
    pub fn from_document(doc: FilePreviewDocument, cx: &mut App) -> Self {
        let text_view = doc.text_view_markdown().map(|md| {
            let owned = md.to_string();
            cx.new(|cx| {
                TextViewState::markdown(&owned, cx)
                    .selectable(true)
                    .hit_testable(true)
            })
        });
        Self {
            doc,
            text_view,
            applied_highlight_sig: Vec::new(),
        }
    }

    pub fn annotation_target_id(&self) -> String {
        self.doc.annotation_target_id()
    }

    /// Synchronizes persistent V3-11 `RangeHighlight` overlays onto the previewed file/Artifact
    /// `TextViewState` for matching draft and submitted annotations.
    pub fn sync_range_highlights(
        &mut self,
        thread: Option<&ThreadSummary>,
        draft_annotations: &[DraftAnnotation],
        focused_annotation_id: Option<&str>,
        theme: &GpuiTheme,
        cx: &mut App,
    ) {
        let Some(tv_entity) = self.text_view.as_ref() else {
            return;
        };
        let target_id = self.annotation_target_id();
        let mut desired: Vec<(Range<usize>, u8, Hsla)> = Vec::new();

        if let Some(thread) = thread {
            for item in &thread.transcript {
                if let TranscriptItem::UserMessage { annotations, .. } = item {
                    for ann in annotations {
                        let is_focused = focused_annotation_id == Some(ann.id.as_str());
                        let (kind, color) = if is_focused {
                            (2, theme.annotation_focused_highlight())
                        } else {
                            (0, theme.annotation_submitted_highlight())
                        };
                        for (tid, range) in ann.all_spans() {
                            if tid == target_id.as_str() && range.start < range.end {
                                desired.push((range, kind, color));
                            }
                        }
                    }
                }
            }
        }

        for ann in draft_annotations {
            let is_focused = focused_annotation_id == Some(ann.id.as_str());
            let (kind, color) = if is_focused {
                (2, theme.annotation_focused_highlight())
            } else {
                (1, theme.annotation_draft_highlight())
            };
            for (tid, range) in ann.all_spans() {
                if tid == target_id.as_str() && range.start < range.end {
                    desired.push((range, kind, color));
                }
            }
        }

        let next_sig: Vec<(usize, usize, u8)> = desired
            .iter()
            .map(|(r, k, _)| (r.start, r.end, *k))
            .collect();
        if next_sig == self.applied_highlight_sig {
            return;
        }
        if next_sig.is_empty() {
            self.applied_highlight_sig.clear();
            tv_entity.update(cx, |tv, cx| tv.clear_range_highlights(cx));
            return;
        }

        let applied = tv_entity.update(cx, |tv, cx| {
            let rendered = tv.rendered_text();
            let mut highlights = Vec::with_capacity(desired.len());
            for (raw_range, _kind, color) in &desired {
                if let Some(rendered_range) = rendered.range_for_source(raw_range.clone()) {
                    highlights.push(RangeHighlight::new(rendered_range, *color));
                }
            }
            if highlights.is_empty() {
                tv.clear_range_highlights(cx);
                false
            } else {
                tv.set_range_highlights(highlights, cx).is_ok()
            }
        });

        if applied {
            self.applied_highlight_sig = next_sig;
        } else {
            self.applied_highlight_sig.clear();
        }
    }

    /// Inspects active window-level `TextSelection` inside this preview `TextViewState`, enabling
    /// the exact same V3-11 floating "添加批注" workflow on Markdown Artifacts & workspace files.
    pub fn inspect_annotatable_selection(
        &self,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<AnnotatableSelection> {
        let tv_entity = self.text_view.as_ref()?;
        if !TextSelection::has_selection(window, cx) {
            return None;
        }
        let tv = tv_entity.read(cx);
        if tv.is_selecting() {
            return None;
        }
        let source_range = tv.selected_source_range()?;
        if source_range.start >= source_range.end {
            return None;
        }
        let selected_piece = tv.selected_text();
        let quote = selected_piece.trim().to_string();
        if quote.is_empty() {
            return None;
        }
        let caret_bounds = tv
            .bounds_for_source_offset(source_range.end, CaretAffinity::Upstream)
            .or_else(|| tv.bounds_for_source_offset(source_range.start, CaretAffinity::Downstream))
            .or_else(|| {
                let b = tv.bounds();
                (!b.is_empty()).then_some(b)
            })?;
        let anchor_point = point(caret_bounds.origin.x, caret_bounds.origin.y);
        Some(AnnotatableSelection {
            target_item_id: self.annotation_target_id(),
            source_range,
            extra_ranges: Vec::new(),
            quote,
            anchor_point,
        })
    }

    /// Calls `TextViewState::reveal_range` on this preview document.
    pub fn reveal_source_range(&self, source_range: Range<usize>, cx: &mut App) -> bool {
        let Some(tv_entity) = self.text_view.as_ref() else {
            return false;
        };
        tv_entity.update(cx, |tv, cx| {
            let rendered = tv.rendered_text();
            if let Some(rendered_range) = rendered.range_for_source(source_range) {
                tv.reveal_range(rendered_range, cx).is_ok()
            } else if !rendered.is_empty() {
                tv.reveal_range(0..0, cx).is_ok()
            } else {
                false
            }
        })
    }
}

/// Controller state for the right-panel "文件" tab owned by [`WorkbenchShell`].
///
/// Guarantees:
/// - Never reads directories until the user actually switches to the "文件" tab (and expands each
///   folder one level at a time).
/// - Hard-blocks all filesystem reads for remote host threads.
/// - Releases cached `Entity<TextViewState>` immediately on thread switch, workspace switch,
///   or remote thread activation.
pub struct RightPanelFilesState {
    pub(crate) panel: super::PanelState,
    pub tree_state: Entity<TreeState>,
    pub workspace_root: Option<String>,
    pub loaded_dirs: BTreeMap<String, WorkspaceDirListing>,
    pub expanded_dirs: BTreeSet<String>,
    pub loading_dirs: BTreeSet<String>,
    pub root_error: Option<String>,
    pub dir_tasks: BTreeMap<String, Task<()>>,
    pub selected_path: Option<String>,
    pub preview_loading_path: Option<String>,
    pub preview_error: Option<String>,
    pub preview_task: Option<Task<()>>,
    pub preview: Option<CachedFilePreview>,
    pub tree_collapsed_for_preview: bool,
    pub pending_reveal_range: Option<(String, Range<usize>)>,
}

impl RightPanelFilesState {
    pub fn new(cx: &mut App) -> Self {
        let tree_state = cx.new(|cx| TreeState::new(cx));
        Self {
            tree_state,
            panel: Default::default(),
            workspace_root: None,
            loaded_dirs: BTreeMap::new(),
            expanded_dirs: BTreeSet::new(),
            loading_dirs: BTreeSet::new(),
            root_error: None,
            dir_tasks: BTreeMap::new(),
            selected_path: None,
            preview_loading_path: None,
            preview_error: None,
            preview_task: None,
            preview: None,
            tree_collapsed_for_preview: false,
            pending_reveal_range: None,
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn has_preview_text_view(&self) -> bool {
        self.preview
            .as_ref()
            .is_some_and(|cached| cached.text_view.is_some())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn has_loaded_tree_data(&self) -> bool {
        !self.loaded_dirs.is_empty() || !self.loading_dirs.is_empty()
    }

    /// Drops the active file preview & its `Entity<TextViewState>` cache cleanly.
    pub fn clear_preview(&mut self) {
        self.preview = None;
        self.preview_task = None;
        self.preview_loading_path = None;
        self.preview_error = None;
        self.selected_path = None;
        self.tree_collapsed_for_preview = false;
        self.pending_reveal_range = None;
    }

    /// Releases preview `Entity<TextViewState>` cache when switching active thread (`V3-17`).
    pub fn evict_preview_on_thread_switch(&mut self) {
        self.clear_preview();
    }

    /// Resets directory tree and preview caches when switching local workspace or activating a
    /// remote host thread (`next_root = None`).
    pub fn reset_for_workspace_or_remote(&mut self, next_root: Option<String>, cx: &mut App) {
        let normalized = next_root
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty());
        if self.workspace_root == normalized && normalized.is_some() {
            return;
        }
        self.workspace_root = normalized;
        self.loaded_dirs.clear();
        self.expanded_dirs.clear();
        self.loading_dirs.clear();
        self.root_error = None;
        self.dir_tasks.clear();
        self.clear_preview();
        self.tree_state.update(cx, |state, cx| {
            state.set_items(Vec::new(), cx);
        });
    }

    /// Checks whether a local workspace root is eligible for loading. Returns `None` for remote
    /// sessions or empty workspace roots (strictly preventing any cross-host browse).
    pub fn eligible_local_root(is_remote: bool, workspace_path: Option<&str>) -> Option<String> {
        if is_remote {
            return None;
        }
        workspace_path
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_string)
    }

    /// Rebuilds the `gpui_component::tree::TreeState` item hierarchy from already-loaded single-level
    /// directory snapshots without touching the filesystem.
    pub fn sync_tree_items(&mut self, cx: &mut App) {
        let items = self.build_children_items("");
        let selected_id = self.selected_path.clone().map(SharedString::from);
        self.tree_state.update(cx, |state, cx| {
            state.set_items(items, cx);
            if let Some(ref target_id) = selected_id
                && let Some(ix) = state.index_of(target_id)
            {
                state.set_selected_index(Some(ix), cx);
            }
        });
    }

    fn build_children_items(&self, dir_rel: &str) -> Vec<TreeItem> {
        let Some(listing) = self.loaded_dirs.get(dir_rel) else {
            return Vec::new();
        };
        listing
            .entries
            .iter()
            .map(|entry| match entry.kind {
                FileTreeNodeKind::Directory => {
                    let is_expanded = self.expanded_dirs.contains(&entry.relative_path);
                    let children = if let Some(sub) = self.loaded_dirs.get(&entry.relative_path) {
                        if sub.entries.is_empty() {
                            vec![
                                TreeItem::new(
                                    format!("{EMPTY_PLACEHOLDER_PREFIX}{}", entry.relative_path),
                                    "（空目录）",
                                )
                                .disabled(true),
                            ]
                        } else {
                            self.build_children_items(&entry.relative_path)
                        }
                    } else {
                        let placeholder_label = if self.loading_dirs.contains(&entry.relative_path)
                        {
                            "加载中…"
                        } else {
                            "展开加载…"
                        };
                        vec![
                            TreeItem::new(
                                format!("{LAZY_PLACEHOLDER_PREFIX}{}", entry.relative_path),
                                placeholder_label,
                            )
                            .disabled(true),
                        ]
                    };
                    TreeItem::new(entry.relative_path.clone(), entry.name.clone())
                        .children(children)
                        .expanded(is_expanded)
                }
                FileTreeNodeKind::File => {
                    TreeItem::new(entry.relative_path.clone(), entry.name.clone())
                }
            })
            .collect()
    }

    pub fn is_placeholder_id(id: &str) -> bool {
        id.starts_with(LAZY_PLACEHOLDER_PREFIX) || id.starts_with(EMPTY_PLACEHOLDER_PREFIX)
    }

    pub fn root_skipped_ignored_dirs(&self) -> usize {
        self.loaded_dirs
            .get("")
            .map_or(0, |listing| listing.skipped_ignored_dirs)
    }

    pub fn root_truncated(&self) -> bool {
        self.loaded_dirs
            .get("")
            .is_some_and(|listing| listing.truncated)
    }
}

pub struct FilesTabRenderProps<'a> {
    pub is_remote: bool,
    pub remote_host_label: Option<&'a str>,
    pub workspace_name: Option<&'a str>,
    pub workspace_path: Option<&'a str>,
    pub files: &'a RightPanelFilesState,
    pub shell: WeakEntity<WorkbenchShell>,
}

/// Renders the right-panel "文件" tab using single-column drill-down (`文件树 → 预览 → 返回`),
/// strict remote-session blocking, lazy single-level directory loading, and read-only preview.
pub fn render_files_tab(
    theme: &GpuiTheme,
    props: FilesTabRenderProps<'_>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    if props.is_remote {
        return render_remote_blocked_state(theme, props.remote_host_label).into_any_element();
    }

    let Some(ws_path) = props.workspace_path.filter(|p| !p.trim().is_empty()) else {
        return render_no_workspace_state(theme).into_any_element();
    };
    let ws_name = props.workspace_name.unwrap_or("当前工作区");
    let has_preview_area = props.files.preview.is_some()
        || props.files.preview_loading_path.is_some()
        || props.files.preview_error.is_some();

    if has_preview_area {
        return div()
            .id("right-panel-files-tab")
            .w_full()
            .flex_1()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .child(render_file_preview_pane(theme, props.files, cx))
            .into_any_element();
    }

    let is_root_loading = props.files.loading_dirs.contains("");
    let root_entries_empty = props
        .files
        .loaded_dirs
        .get("")
        .is_some_and(|l| l.entries.is_empty());
    let skipped_ignored = props.files.root_skipped_ignored_dirs();
    let root_truncated = props.files.root_truncated();

    let tree_theme = theme.clone();
    let tree_shell = props.shell.clone();
    let menu_shell = props.shell.clone();
    let selected_path = props.files.selected_path.clone();

    div()
        .id("right-panel-files-tab")
        .w_full()
        .flex_1()
        .min_h(px(0.))
        .flex()
        .flex_col()
        .gap(px(8.))
        // Compact workspace header strip (strictly read-only badge + manual refresh)
        .child(
            div()
                .w_full()
                .px(px(10.))
                .py(px(7.))
                .rounded(theme.r_control)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line)
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .flex_shrink_0()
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
                                .path(IconName::Folder.path())
                                .size(px(13.))
                                .flex_shrink_0()
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .truncate()
                                .child(ws_name.to_string()),
                        )
                        .child(
                            div()
                                .px(px(6.))
                                .h(px(24.))
                                .rounded(theme.r_chip)
                                .bg(theme.raised)
                                .border_1()
                                .border_color(theme.line)
                                .flex()
                                .items_center()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size))
                                        .text_color(theme.text_faint)
                                        .child("只读"),
                                ),
                        ),
                )
                .child(
                    div()
                        .id("btn-files-refresh-tree")
                        .w(px(22.))
                        .h(px(22.))
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.refresh_right_panel_files_tree(cx);
                        }))
                        .child(
                            svg()
                                .path(IconName::RotateCcw.path())
                                .size(px(11.))
                                .text_color(theme.text_faint),
                        ),
                ),
        )
        // Lazy single-level file tree section (full height in single-column tree stage)
        .child(
            div()
                .id("right-files-tree-box")
                .w_full()
                .flex_1()
                .min_h(px(160.))
                .rounded(theme.r_shell)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line)
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(if let Some(ref err) = props.files.root_error {
                    div()
                        .p(px(12.))
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.signal(SignalPriority::Error).ink)
                        .child(err.clone())
                        .into_any_element()
                } else if is_root_loading && !props.files.loaded_dirs.contains_key("") {
                    div()
                        .p(px(14.))
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .child(format!("正在按需读取目录：{ws_path}"))
                        .into_any_element()
                } else if root_entries_empty {
                    div()
                        .p(px(14.))
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .child("当前工作区目录为空（或仅含已跳过的构建/版本目录）")
                        .into_any_element()
                } else {
                    div()
                        .flex_1()
                        .min_h(px(0.))
                        .w_full()
                        .p(px(4.))
                        .child(
                            tree(&props.files.tree_state, move |ix, entry, selected, _, _| {
                                let id_str = entry.item().id.to_string();
                                let is_placeholder =
                                    RightPanelFilesState::is_placeholder_id(&id_str);
                                let is_folder = entry.is_folder();
                                let is_expanded = entry.is_expanded();
                                let is_active_file = !is_folder
                                    && !is_placeholder
                                    && selected_path.as_deref() == Some(id_str.as_str());
                                let indent = px((entry.depth() as f32) * 14.0 + 6.0);
                                let row_shell = tree_shell.clone();
                                let click_path = id_str.clone();
                                let icon = if is_folder {
                                    IconName::Folder
                                } else {
                                    IconName::FileText
                                };
                                let icon_color = if is_placeholder {
                                    tree_theme.text_ghost
                                } else {
                                    tree_theme.text_muted
                                };
                                let label_color = if is_placeholder {
                                    tree_theme.text_faint
                                } else if is_active_file || selected {
                                    tree_theme.text
                                } else {
                                    tree_theme.text_muted
                                };

                                ListItem::new(ix)
                                    .h(px(28.))
                                    .px(px(6.))
                                    .pl(indent)
                                    .rounded(tree_theme.r_control)
                                    .when(is_active_file, |item| item.bg(tree_theme.active))
                                    .when(!is_folder && !is_placeholder, |item| {
                                        item.cursor_pointer()
                                            .on_click(move |_, _, cx| {
                                                let _ = row_shell.update(cx, |this, cx| {
                                                    this.open_workspace_file_preview(
                                                        click_path.clone(),
                                                        cx,
                                                    );
                                                });
                                            })
                                    })
                                    .child(
                                        div()
                                            .w_full()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(5.))
                                            .overflow_hidden()
                                            .when(is_folder, |row| {
                                                row.child(
                                                    svg()
                                                        .path(if is_expanded {
                                                            IconName::ChevronDown.path()
                                                        } else {
                                                            IconName::ChevronRight.path()
                                                        })
                                                        .size(px(11.))
                                                        .flex_shrink_0()
                                                        .text_color(tree_theme.text_faint),
                                                )
                                            })
                                            .when(!is_folder && !is_placeholder, |row| {
                                                row.child(div().w(px(11.)).flex_shrink_0())
                                            })
                                            .when(!is_placeholder, |row| {
                                                row.child(
                                                    svg()
                                                        .path(icon.path())
                                                        .size(px(12.))
                                                        .flex_shrink_0()
                                                        .text_color(icon_color),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w(px(0.))
                                                    .text_size(px(tree_theme.typo.caption_size))
                                                    .font_weight(if is_active_file {
                                                        gpui::FontWeight::SEMIBOLD
                                                    } else {
                                                        gpui::FontWeight::NORMAL
                                                    })
                                                    .text_color(label_color)
                                                    .truncate()
                                                    .child(entry.item().label.clone()),
                                            ),
                                    )
                            })
                            .context_menu(move |_ix, entry, menu, _window, _cx| {
                                let rel_path = entry.item().id.to_string();
                                if RightPanelFilesState::is_placeholder_id(&rel_path) {
                                    return menu;
                                }
                                let is_folder = entry.is_folder();
                                let mention_shell = menu_shell.clone();
                                let mention_path = rel_path.clone();
                                let mention_label = if is_folder {
                                    "@ 引用目录路径到输入坞"
                                } else {
                                    "@ 引用路径到输入坞"
                                };
                                let menu = menu.item(
                                    PopupMenuItem::new(mention_label).on_click(
                                        move |_, window, cx| {
                                            let _ = mention_shell.update(cx, |this, cx| {
                                                this.insert_file_path_mention_to_composer(
                                                    mention_path.clone(),
                                                    window,
                                                    cx,
                                                );
                                            });
                                        },
                                    ),
                                );
                                if !is_folder {
                                    let preview_shell = menu_shell.clone();
                                    let preview_path = rel_path;
                                    menu.item(PopupMenuItem::new("只读预览").on_click(
                                        move |_, _, cx| {
                                            let _ = preview_shell.update(cx, |this, cx| {
                                                this.open_workspace_file_preview(
                                                    preview_path.clone(),
                                                    cx,
                                                );
                                            });
                                        },
                                    ))
                                } else {
                                    menu
                                }
                            }),
                        )
                        .into_any_element()
                })
                // Footer hint: skipped noisy directories & right-click tip
                .child(
                    div()
                        .px(px(9.))
                        .py(px(4.))
                        .border_t_1()
                        .border_color(theme.line)
                        .bg(theme.raised.opacity(0.65))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(6.))
                        .flex_shrink_0()
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_faint)
                                .truncate()
                                .child("点击预览 · 右键 @ 引用路径"),
                        )
                        .when(skipped_ignored > 0 || root_truncated, |row| {
                            let mut notes = Vec::new();
                            if skipped_ignored > 0 {
                                notes.push(format!("已跳过 {skipped_ignored} 个噪音目录"));
                            }
                            if root_truncated {
                                notes.push("已截断超长目录".to_string());
                            }
                            row.child(
                                div()
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_faint)
                                    .font_features(theme.tabular_nums())
                                    .flex_shrink_0()
                                    .child(notes.join(" · ")),
                            )
                        }),
                ),
        )
        .into_any_element()
}

fn render_file_preview_pane(
    theme: &GpuiTheme,
    files: &RightPanelFilesState,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let header_path = files
        .preview
        .as_ref()
        .map(|p| p.doc.relative_path.clone())
        .or_else(|| files.preview_loading_path.clone())
        .unwrap_or_else(|| "文件预览".to_string());
    let badge_label = files.preview.as_ref().map(|p| p.doc.badge_label());
    let size_label = files
        .preview
        .as_ref()
        .map(|p| format_file_size_label(p.doc.total_bytes));
    let can_mention_rel = files
        .preview
        .as_ref()
        .filter(|p| p.doc.is_workspace_relative)
        .map(|p| p.doc.relative_path.clone());
    let is_truncated = files.preview.as_ref().is_some_and(|p| p.doc.truncated);
    let is_markdown = files.preview.as_ref().is_some_and(|p| p.doc.is_markdown());

    div()
        .id("right-files-preview-pane")
        .w_full()
        .flex_1()
        .min_h(px(0.))
        .rounded(theme.r_shell)
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line)
        .overflow_hidden()
        .flex()
        .flex_col()
        // Preview header bar (`← 返回` single-column navigation + path + @ mention)
        .child(
            div()
                .px(px(10.))
                .py(px(7.))
                .border_b_1()
                .border_color(theme.line)
                .bg(theme.panel)
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .flex_shrink_0()
                .child(
                    div()
                        .id("btn-close-file-preview")
                        .h(px(26.))
                        .px(px(7.))
                        .rounded(theme.r_control)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(3.))
                        .flex_shrink_0()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.close_right_file_preview(window, cx);
                        }))
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text_muted)
                                .child("← 返回"),
                        ),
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
                                .font(theme.fonts.mono_font.clone())
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .truncate()
                                .child(header_path),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.))
                                .when_some(badge_label, |row, label| {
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
                                            .child(
                                                div()
                                                    .text_size(px(theme.typo.caption_size))
                                                    .font_weight(gpui::FontWeight::MEDIUM)
                                                    .text_color(theme.text_muted)
                                                    .child(label),
                                            ),
                                    )
                                })
                                .when_some(size_label, |row, sz| {
                                    row.child(
                                        div()
                                            .font(theme.fonts.mono_font.clone())
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(theme.text_faint)
                                            .font_features(theme.tabular_nums())
                                            .child(sz),
                                    )
                                })
                                .when(is_markdown, |row| {
                                    row.child(
                                        div()
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(theme.text_faint)
                                            .child("· 支持划词批注"),
                                    )
                                }),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .flex_shrink_0()
                        .when_some(can_mention_rel.clone(), |row, rel| {
                            row.child(
                                div()
                                    .id("btn-preview-mention-path")
                                    .h(px(26.))
                                    .px(px(7.))
                                    .rounded(theme.r_control)
                                    .bg(theme.panel)
                                    .border_1()
                                    .border_color(theme.line_strong)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover))
                                    .active(|s| s.bg(theme.active))
                                    .flex()
                                    .items_center()
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.insert_file_path_mention_to_composer(
                                            rel.clone(),
                                            window,
                                            cx,
                                        );
                                    }))
                                    .child(
                                        div()
                                            .text_size(px(theme.typo.caption_size))
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(theme.text)
                                            .child("@ 引用"),
                                    ),
                            )
                        })
                        .when_some(can_mention_rel, |row, rel| {
                            row.child(
                                div()
                                    .id("btn-files-refresh-preview")
                                    .w(px(24.))
                                    .h(px(24.))
                                    .rounded(theme.r_control)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover))
                                    .active(|s| s.bg(theme.active))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.open_workspace_file_preview(rel.clone(), cx);
                                    }))
                                    .child(
                                        svg()
                                            .path(IconName::RotateCcw.path())
                                            .size(px(11.))
                                            .text_color(theme.text_faint),
                                    ),
                            )
                        }),
                ),
        )
        // Truncation banner when file exceeds safe 512 KiB preview limit
        .when(is_truncated, |pane| {
            let sig = theme.signal(SignalPriority::Pending);
            pane.child(
                div()
                    .px(px(10.))
                    .py(px(5.))
                    .bg(sig.bg)
                    .border_b_1()
                    .border_color(sig.border)
                    .text_size(px(theme.typo.caption_size))
                    .text_color(sig.ink)
                    .font_features(theme.tabular_nums())
                    .flex_shrink_0()
                    .child("文件超过 512 KiB 上限，仅只读预览前 512 KiB（已安全截断）"),
            )
        })
        // Scrollable preview content body
        .child(
            div()
                .id("right-files-preview-scroll")
                .flex_1()
                .min_h(px(0.))
                .w_full()
                .p(px(12.))
                .overflow_y_scroll()
                .child(if let Some(ref err) = files.preview_error {
                    let err_sig = theme.signal(SignalPriority::Error);
                    div()
                        .p(px(10.))
                        .rounded(theme.r_control)
                        .bg(err_sig.bg)
                        .border_1()
                        .border_color(err_sig.border)
                        .text_size(px(theme.typo.caption_size))
                        .text_color(err_sig.ink)
                        .child(err.clone())
                        .into_any_element()
                } else if files.preview_loading_path.is_some() && files.preview.is_none() {
                    div()
                        .py(px(18.))
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .child("正在异步加载只读预览…")
                        .into_any_element()
                } else if let Some(ref cached) = files.preview {
                    match &cached.doc.content {
                        FilePreviewContent::Binary { reason } => div()
                            .w_full()
                            .p(px(14.))
                            .rounded(theme.r_control)
                            .bg(theme.inset)
                            .border_1()
                            .border_color(theme.line)
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                svg()
                                    .path(IconName::ShieldAlert.path())
                                    .size(px(18.))
                                    .text_color(theme.text_faint),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child("不可预览的二进制文件"),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_muted)
                                    .child(reason.clone()),
                            )
                            .into_any_element(),
                        FilePreviewContent::Markdown { .. } => {
                            if let Some(ref tv_state) = cached.text_view {
                                div()
                                    .w_full()
                                    .text_size(px(theme.typo.ui_sm_size))
                                    .line_height(px(theme.typo.ui_sm_line_height))
                                    .text_color(theme.text)
                                    .child(
                                        TextView::new(tv_state)
                                            .selectable(true)
                                            .scrollable(false)
                                            .style(theme.markdown_text_view_style())
                                            .inline_code_style(theme.inline_code_text_view_style()),
                                    )
                                    .into_any_element()
                            } else {
                                div().into_any_element()
                            }
                        }
                        FilePreviewContent::Code { .. } | FilePreviewContent::PlainText { .. } => {
                            if let Some(ref tv_state) = cached.text_view {
                                div()
                                    .w_full()
                                    .text_size(px(theme.typo.code_size))
                                    .line_height(px(theme.typo.code_line_height))
                                    .text_color(theme.text)
                                    .child(
                                        TextView::new(tv_state)
                                            .selectable(true)
                                            .scrollable(false)
                                            .style(theme.code_preview_text_view_style())
                                            .inline_code_style(theme.inline_code_text_view_style()),
                                    )
                                    .into_any_element()
                            } else {
                                div().into_any_element()
                            }
                        }
                    }
                } else {
                    div().into_any_element()
                }),
        )
}

fn render_remote_blocked_state(
    theme: &GpuiTheme,
    remote_host_label: Option<&str>,
) -> impl IntoElement {
    let warn_sig = theme.signal(SignalPriority::Pending);
    div()
        .id("right-files-remote-blocked")
        .w_full()
        .p(px(16.))
        .rounded(theme.r_shell)
        .bg(theme.inset)
        .border_1()
        .border_color(warn_sig.border)
        .flex()
        .flex_col()
        .items_center()
        .gap(px(8.))
        .child(
            svg()
                .path(IconName::ShieldAlert.path())
                .size(px(20.))
                .text_color(warn_sig.ink),
        )
        .child(
            div()
                .text_size(px(theme.typo.ui_sm_size))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .child(REMOTE_FILE_BROWSE_BLOCKED_MESSAGE),
        )
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_muted)
                .child(match remote_host_label {
                    Some(host) => format!(
                        "当前处于远端主机（{host}）会话，已硬禁用跨机文件树浏览与文件读取。"
                    ),
                    None => "当前处于远端主机会话，已硬禁用跨机文件树浏览与文件读取。".to_string(),
                }),
        )
}

fn render_no_workspace_state(theme: &GpuiTheme) -> impl IntoElement {
    div()
        .id("right-files-no-workspace")
        .w_full()
        .p(px(18.))
        .rounded(theme.r_shell)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .flex()
        .flex_col()
        .items_center()
        .gap(px(6.))
        .child(
            svg()
                .path(IconName::Folder.path())
                .size(px(18.))
                .text_color(theme.text_faint),
        )
        .child(
            div()
                .text_size(px(theme.typo.ui_sm_size))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.text)
                .child("尚未选择本机工作区"),
        )
        .child(
            div()
                .text_size(px(theme.typo.caption_size))
                .text_color(theme.text_muted)
                .child("在左侧「项目」打开本地目录后，即可按需浏览文件与只读预览。"),
        )
}

/// Verifies V3-17 headless GPUI behavior inside the process's single `gpui_platform::headless()`
/// session (Windows `gpui-pre-platform` cannot restart a second headless event loop after `cx.quit()`):
/// - `gpui-component` `syntect` feature installs the default code-block highlighter on `TextView`;
/// - Markdown Artifact preview reuses V3-11 `RangeHighlight` & `reveal_range`;
/// - Code file preview creates a `TextViewState` backed by a `syntect` fenced block;
/// - Thread switch, workspace switch, and remote-session switch all release cached `Entity<TextViewState>`.
#[cfg(test)]
pub(crate) fn verify_v3_17_headless_preview_and_cache_eviction(cx: &mut App) {
    use crate::theme::FontConfig;
    use workbench_core::model::{DEFAULT_MAX_FILE_PREVIEW_BYTES, read_workspace_file_preview};
    use workbench_core::theme::ThemeMode;

    assert!(
        gpui_base::TextViewDefaults::global(cx).has_code_block_highlighter(),
        "gpui-component `syntect` feature must install default code block highlighter"
    );

    let unique = format!(
        "wb-v3-17-app-evict-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let root_a = std::env::temp_dir().join(format!("{unique}-a"));
    let root_b = std::env::temp_dir().join(format!("{unique}-b"));
    std::fs::create_dir_all(&root_a).unwrap();
    std::fs::create_dir_all(&root_b).unwrap();
    let md_body = "# Plan\n\nHello **V3-17** artifact.\n";
    std::fs::write(root_a.join("plan.md"), md_body).unwrap();
    std::fs::write(root_a.join("lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();

    let md_doc =
        read_workspace_file_preview(&root_a, "plan.md", DEFAULT_MAX_FILE_PREVIEW_BYTES)
            .expect("load markdown preview doc");
    let rs_doc =
        read_workspace_file_preview(&root_a, "lib.rs", DEFAULT_MAX_FILE_PREVIEW_BYTES)
            .expect("load rust preview doc");

    let theme = GpuiTheme::new(ThemeMode::Dark, FontConfig::detect(cx));
    let mut state = RightPanelFilesState::new(cx);
    state.workspace_root = Some(root_a.to_string_lossy().to_string());

    // 1. Markdown Artifact preview reuses V3-11 RangeHighlight & reveal_range.
    let mut md_cached = CachedFilePreview::from_document(md_doc.clone(), cx);
    assert!(md_cached.text_view.is_some());
    let ann = DraftAnnotation::new(
        "ann-art-1",
        md_cached.annotation_target_id(),
        0.."# Plan".len(),
        "# Plan",
        "补充里程碑说明",
    );
    md_cached.sync_range_highlights(
        None,
        std::slice::from_ref(&ann),
        Some("ann-art-1"),
        &theme,
        cx,
    );
    assert_eq!(md_cached.applied_highlight_sig.len(), 1);
    assert!(md_cached.reveal_source_range(ann.primary_range(), cx));

    // 2. Code file preview creates TextViewState backed by syntect fenced block.
    let rs_cached = CachedFilePreview::from_document(rs_doc, cx);
    assert!(rs_cached.text_view.is_some());

    state.preview = Some(md_cached);
    assert!(state.has_preview_text_view());

    // 3. Switching threads immediately evicts preview `Entity<TextViewState>`.
    state.evict_preview_on_thread_switch();
    assert!(!state.has_preview_text_view());
    assert!(state.preview.is_none());

    // 4. Switching workspace releases both tree listings and preview `Entity<TextViewState>`.
    state.loaded_dirs.insert(
        String::new(),
        WorkspaceDirListing {
            dir_relative_path: String::new(),
            entries: Vec::new(),
            skipped_ignored_dirs: 0,
            truncated: false,
        },
    );
    state.preview = Some(CachedFilePreview::from_document(md_doc.clone(), cx));
    assert!(state.has_preview_text_view());
    assert!(state.has_loaded_tree_data());

    state.reset_for_workspace_or_remote(Some(root_b.to_string_lossy().to_string()), cx);
    assert!(!state.has_preview_text_view());
    assert!(!state.has_loaded_tree_data());

    // 5. Activating remote session clears root & preview `Entity<TextViewState>`.
    state.preview = Some(CachedFilePreview::from_document(md_doc, cx));
    state.reset_for_workspace_or_remote(None, cx);
    assert_eq!(state.workspace_root, None);
    assert!(!state.has_preview_text_view());
    assert!(!state.has_loaded_tree_data());

    let _ = std::fs::remove_dir_all(&root_a);
    let _ = std::fs::remove_dir_all(&root_b);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::right_panel::RightPanelViewTab;
    use workbench_core::layout::{LayoutState, WindowChromeMode};

    #[test]
    fn wo039_git_groups_keep_both_columns_and_literal_paths() {
        let rows = parse_status("MM src/a b.rs\0UU 冲突\0?? -x\0 D old\0A  new\0").unwrap();
        assert_eq!(rows.len(), 6);
        assert_eq!(rows[0].group, GitGroup::Conflict);
        assert_eq!(rows.iter().filter(|r| r.path == "src/a b.rs").count(), 2);
        assert_eq!(rows.last().unwrap().group, GitGroup::Untracked);
        assert!(parse_status("?? ../outside\0").is_err());
    }

    #[test]
    fn v3_17_remote_session_hard_disables_file_tree_and_three_tabs_preserve_zero_width_jitter() {
        // 1. Remote session hard-disables local workspace root resolution.
        assert_eq!(
            RightPanelFilesState::eligible_local_root(true, Some("D:/Projects/demo")),
            None
        );
        assert_eq!(
            RightPanelFilesState::eligible_local_root(false, Some("   ")),
            None
        );
        assert_eq!(
            RightPanelFilesState::eligible_local_root(false, Some("D:/Projects/demo")),
            Some("D:/Projects/demo".to_string())
        );

        // 2. Placeholder nodes are never treated as real files/folders.
        assert!(RightPanelFilesState::is_placeholder_id("__wb_lazy__:src"));
        assert!(RightPanelFilesState::is_placeholder_id("__wb_empty__:docs"));
        assert!(!RightPanelFilesState::is_placeholder_id("src/main.rs"));

        // 3. Three right-panel tabs (`Changes` / `Files` / `Session`) map cleanly without changing width.
        assert_eq!(RightPanelViewTab::Changes.index(), 0);
        assert_eq!(RightPanelViewTab::Files.index(), 1);
        assert_eq!(RightPanelViewTab::Session.index(), 2);
        assert_eq!(RightPanelViewTab::Changes.label(), "改动");
        assert_eq!(RightPanelViewTab::Files.label(), "文件");
        assert_eq!(RightPanelViewTab::Session.label(), "会话");

        let mut layout = LayoutState::new(WindowChromeMode::Custom);
        layout.set_right_panel_width(360.0, 1440.0);
        let m_session = layout.metrics(1440.0, 860.0);
        assert_eq!(m_session.right_panel_width, 360.0);
        assert!(m_session.right_panel_width >= 360.0);
    }
}
